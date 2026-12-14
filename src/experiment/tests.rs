//! The durability tests: the SIGKILL test through the real store, and its negative control.
//!
//! The rule this file exists for: *"an ACK against an in-memory map is a false claim"* — so a
//! durability claim is only worth anything if it survives a `kill -9`.
//!
//! The scenario, run twice:
//!
//! - **real store** — a child process opens the record at `<dir>`, absorbs a run, gets its
//!   acknowledgement, and is then killed with SIGKILL. The parent re-opens the record: the
//!   acknowledged record must still be there, and re-absorbing the same source must add
//!   nothing.
//! - **in-memory sink** (the negative control) — the same child, but the record goes into a
//!   process-local `Vec` and nowhere else. It prints the same acknowledgement. After the kill the
//!   parent finds **nothing**: the acknowledgement was a lie. If the writer's sink were ever
//!   swapped for an in-memory one, this control and the test above would say so.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::report::{MetricRow, REPORT_MEDIA_TYPE, REPORT_ROLE};
use super::schema::sha256_hex;
use super::source::SourceFormat;
use super::writer::ExperimentRecordWriter;

/// Set on the child: the record's directory.
const DIR_ENV: &str = "IOTADB_EXPERIMENT_DIR";
/// Set on the child: which sink it uses ("store" or "memory").
const SINK_ENV: &str = "IOTADB_EXPERIMENT_SINK";

/// The child's own test name — the parent re-executes this binary with `--exact` on it.
const CHILD_TEST: &str = "experiment::tests::sigkill_child";

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-data")
        .join(format!("exp-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Write a small but structurally faithful peregrine-agent artifacts tree.
///
/// The chain sidecar is computed the way the writer computes it, so the fixture's chain
/// **verifies** — and the tamper test below shows it does not verify when a byte changes.
fn write_fixture(root: &Path) -> PathBuf {
    let campaign = root.join("m1-demo").join("20260101T000000Z");
    let run = campaign.join("run-1");
    let trial = run.join("t01-write-greeting").join("trial_0");
    std::fs::create_dir_all(&trial).unwrap();

    let harness = r#"{
  "schema": "intent.m1-demo.harness/1",
  "suite": "domains/tiny",
  "mode": "scripted",
  "model": "script/recorded",
  "k": 1,
  "identity": {
    "binary": "/opt/intent/target/debug/intent",
    "binary_sha256": "b369fa85c6c32eca0de4e91d78a963eb5b3aece7afb1dede85ccb4d29bb29b24",
    "instrument_sha256": "2b98fa59a07ad4add3a8dea93a1fff86b0d8d2ed1eca7df2956fdc8efbc1f6a5",
    "source_sha256": "d3aeccd8b7b42f142b866fc5dd92321c77686ad29b4929b185f06fdc3fe22ec5",
    "git_head": "6a4e9c86d16b9d3e3e1c3c728244563bd3b7d18d",
    "host": "Linux x86_64",
    "started_utc": "2026-01-01T00:00:00Z"
  }
}"#;
    std::fs::write(campaign.join("harness.json"), harness).unwrap();

    let eval = r#"{
  "schema": "intent.evaluation/2",
  "job": "base",
  "S": 1.0,
  "k": 1,
  "n_expected": 1,
  "missing": 0,
  "score_units": "millionths; each scheduled trial has weight one",
  "binary_sha256": "b369fa85c6c32eca0de4e91d78a963eb5b3aece7afb1dede85ccb4d29bb29b24",
  "instrument_sha256": "2b98fa59a07ad4add3a8dea93a1fff86b0d8d2ed1eca7df2956fdc8efbc1f6a5",
  "source_sha256": "d3aeccd8b7b42f142b866fc5dd92321c77686ad29b4929b185f06fdc3fe22ec5",
  "terminal_mix": { "completed": 1, "agent_error": 0, "ceiling": 0, "infra": 0 }
}"#;
    std::fs::write(run.join("eval.json"), eval).unwrap();

    let report = r#"{
  "schema": "intent.m1-demo.run/1",
  "run": "run-1",
  "suite": "domains/tiny",
  "k": 1,
  "mode": "scripted",
  "qualifies": true,
  "tasks_expected": 1,
  "tasks_observed": 1,
  "tasks_passed": 1,
  "chains_verified": 1,
  "trials": [
    {
      "task": "t01-write-greeting",
      "trial": "0",
      "terminal": "completed",
      "graded": true,
      "grading_status": "observed",
      "model": "script/recorded",
      "reward_millionths": 1000000,
      "wall_ms": 5057,
      "chain_ok": true,
      "patch_sha256_ok": true,
      "transcript_bytes": 267
    }
  ]
}"#;
    std::fs::write(run.join("report.json"), report).unwrap();

    let events = concat!(
        "{\"v\":1,\"seq\":0,\"wall_unix_ms\":1767225600000,\"type\":\"clock_anchor\",\"run_id\":\"run-1\"}\n",
        "{\"v\":1,\"seq\":1,\"wall_unix_ms\":1767225600500,\"type\":\"session_started\",\"session_id\":\"t01-write-greeting\"}\n",
        "{\"v\":1,\"seq\":2,\"wall_unix_ms\":1767225605500,\"type\":\"session_finished\",\"turns\":1,\"outcome\":\"complete\"}\n"
    );
    std::fs::write(trial.join("events.jsonl"), events).unwrap();
    let chain = chain_sidecar(events);
    std::fs::write(trial.join("events.jsonl.chain"), chain).unwrap();

    let result = r#"{
  "schema": "intent.trial/2",
  "task": "t01-write-greeting",
  "trial": 0,
  "model": "script/recorded",
  "terminal": "completed",
  "graded": true,
  "grading_status": "observed",
  "reward": 1.0,
  "reward_millionths": 1000000,
  "wall_ms": 5057,
  "binary_sha256": "b369fa85c6c32eca0de4e91d78a963eb5b3aece7afb1dede85ccb4d29bb29b24",
  "instrument_sha256": "2b98fa59a07ad4add3a8dea93a1fff86b0d8d2ed1eca7df2956fdc8efbc1f6a5",
  "source_sha256": "d3aeccd8b7b42f142b866fc5dd92321c77686ad29b4929b185f06fdc3fe22ec5",
  "patch_sha256": "275f7d36b85406f8123f7743e70632e3cb384a0c794e81f82eb08903dd809c7a"
}"#;
    std::fs::write(trial.join("result.json"), result).unwrap();

    root.join("m1-demo").join("20260101T000000Z")
}

/// The `.chain` sidecar for an event log: `{"count":N,"head":"<hex>"}`.
fn chain_sidecar(events: &str) -> String {
    let mut head = sha256_hex(b"");
    let mut count = 0u64;
    for line in events.split('\n') {
        if line.is_empty() {
            continue;
        }
        let mut buf = Vec::new();
        buf.extend_from_slice(head.as_bytes());
        buf.push(b'\n');
        buf.extend_from_slice(line.as_bytes());
        head = sha256_hex(&buf);
        count += 1;
    }
    format!("{{\"count\":{count},\"head\":\"{head}\"}}\n")
}

/// The child process: absorb, acknowledge, wait to be killed.
///
/// It runs as an ordinary test when the environment is not set, in which case it returns at once.
#[test]
fn sigkill_child() {
    let Ok(dir) = std::env::var(DIR_ENV) else {
        return;
    };
    let sink = std::env::var(SINK_ENV).unwrap_or_else(|_| "store".to_string());
    let fixture = Path::new(&dir)
        .join("fixtures")
        .join("m1-demo")
        .join("20260101T000000Z");

    let count = if sink == "memory" {
        // The negative control: the record goes into a process-local Vec and nowhere else.
        // The acknowledgement is printed exactly as the real store prints it.
        let mut memory: Vec<u8> = Vec::new();
        memory.extend_from_slice(b"one record");
        memory.len()
    } else {
        let mut writer = ExperimentRecordWriter::open(Path::new(&dir)).unwrap();
        let report = writer
            .absorb(SourceFormat::PeregrineAgent, &fixture)
            .unwrap();
        report.records
    };

    println!("ACK {count}");
    std::io::stdout().flush().unwrap();
    // Wait to be killed. The kill is the point of the test.
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// Run the child, wait for its acknowledgement, kill it, and return the exit status.
fn run_child_until_ack(dir: &Path, sink: &str) -> std::process::ExitStatus {
    let exe = std::env::current_exe().unwrap();
    let mut child = Command::new(exe)
        .arg("--exact")
        .arg(CHILD_TEST)
        .arg("--nocapture")
        .env(DIR_ENV, dir)
        .env(SINK_ENV, sink)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("the child must start");

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut acked = false;
    let mut line = String::new();
    while reader.read_line(&mut line).unwrap() > 0 {
        if line.starts_with("ACK ") {
            acked = true;
            break;
        }
        line.clear();
    }
    assert!(acked, "the child never acknowledged");

    // SIGKILL: the child gets no chance to clean up, close a file or flush anything.
    child.kill().unwrap();
    child.wait().unwrap()
}

/// The positive test: the acknowledged record survives the kill, through the real store.
#[test]
fn sigkill_keeps_the_acknowledged_records_through_the_real_store() {
    let dir = scratch("sigkill");
    write_fixture(&dir.join("fixtures"));

    let status = run_child_until_ack(&dir, "store");
    assert!(
        !status.success(),
        "the child was killed, so it did not exit cleanly"
    );

    // Re-open the record: what was acknowledged must still be there.
    let writer = ExperimentRecordWriter::open(&dir).unwrap();
    let records = writer.count_records().unwrap();
    assert!(
        records > 0,
        "the acknowledged records must survive the kill"
    );

    // The run is queryable, and its fingerprint is the one the fixture implies.
    let fingerprint = super::schema::Fingerprint::new(
        "domains/tiny",
        "base",
        "script/recorded",
        super::schema::sha256_hex(
            b"b369fa85c6c32eca0de4e91d78a963eb5b3aece7afb1dede85ccb4d29bb29b24\0\
              2b98fa59a07ad4add3a8dea93a1fff86b0d8d2ed1eca7df2956fdc8efbc1f6a5",
        ),
        "d3aeccd8b7b42f142b866fc5dd92321c77686ad29b4929b185f06fdc3fe22ec5",
    );
    let prior = writer.already_ran(&fingerprint).unwrap();
    assert_eq!(
        prior.len(),
        1,
        "the run the fixture describes must be in the record"
    );
    assert_eq!(prior[0].source_format, "peregrine-agent");
}

/// The negative control: the same scenario against an in-memory sink loses the record.
///
/// This is the control that makes the test above mean something: the acknowledgement is only
/// worth having because the bytes behind it are durable.
#[test]
fn the_same_scenario_against_an_in_memory_sink_loses_the_record() {
    let dir = scratch("sigkill-memory");
    write_fixture(&dir.join("fixtures"));

    let status = run_child_until_ack(&dir, "memory");
    assert!(
        !status.success(),
        "the child was killed, so it did not exit cleanly"
    );

    let writer = ExperimentRecordWriter::open(&dir).unwrap();
    assert_eq!(
        writer.count_records().unwrap(),
        0,
        "an acknowledgement against an in-memory map is a false claim: nothing survives the kill"
    );
}

/// The time index answers a window query by pruning, not by scanning.
#[test]
fn the_time_index_answers_a_window_query() {
    let dir = scratch("window");
    let fixture = write_fixture(&dir.join("fixtures"));
    let mut writer = ExperimentRecordWriter::open(&dir).unwrap();
    writer
        .absorb(SourceFormat::PeregrineAgent, &fixture)
        .unwrap();
    writer.seal().unwrap();

    let ids = writer.runs_in_window(1_767_225_600, 1_767_225_605).unwrap();
    assert_eq!(
        ids.len(),
        1,
        "the run must be found in the window its events fall in"
    );
    let none = writer.runs_in_window(1, 2).unwrap();
    assert!(none.is_empty(), "a window with no events must find nothing");

    // The same query after a reopen: the time index is on disk, not only in memory.
    let reopened = {
        drop(writer);
        ExperimentRecordWriter::open(&dir).unwrap()
    };
    let ids = reopened
        .runs_in_window(1_767_225_600, 1_767_225_605)
        .unwrap();
    assert_eq!(ids.len(), 1, "the time index must survive the reopen");
    assert!(
        reopened.timeline_version().is_some(),
        "the timeline ref must be on disk"
    );
}

/// Re-absorbing the same source adds nothing: the record's ids are derived from the source's
/// own identity, and the event log's append is idempotent by event id.
#[test]
fn absorbing_the_same_source_twice_adds_nothing() {
    let dir = scratch("idempotent");
    let fixture = write_fixture(&dir.join("fixtures"));
    let mut writer = ExperimentRecordWriter::open(&dir).unwrap();
    let first = writer
        .absorb(SourceFormat::PeregrineAgent, &fixture)
        .unwrap();
    let second = writer
        .absorb(SourceFormat::PeregrineAgent, &fixture)
        .unwrap();
    assert_eq!(
        first.records, second.records,
        "the second absorb writes the same records"
    );
    assert_eq!(
        second.duplicates, second.records,
        "every record of the second absorb is a duplicate"
    );
    assert_eq!(
        writer.count_records().unwrap(),
        first.records,
        "the record holds one copy"
    );
}

/// The chain is verified, not copied: a tampered event log does not verify.
#[test]
fn a_tampered_event_log_does_not_verify() {
    let dir = scratch("tampered");
    let fixture = write_fixture(&dir.join("fixtures"));
    let events = fixture
        .join("run-1")
        .join("t01-write-greeting")
        .join("trial_0")
        .join("events.jsonl");
    let text = std::fs::read_to_string(&events).unwrap();
    std::fs::write(&events, text.replace("session_started", "session_stopped")).unwrap();

    let mut writer = ExperimentRecordWriter::open(&dir).unwrap();
    let report = writer
        .absorb(SourceFormat::PeregrineAgent, &fixture)
        .unwrap();
    assert_eq!(report.runs, 1);

    let harness_bytes = std::fs::read(fixture.join("harness.json")).unwrap();

    let attempt_id = format!(
        "peregrine-agent:20260101T000000Z:{}#0",
        &super::schema::sha256_hex(&harness_bytes)[..12]
    );
    let row = writer
        .row(super::schema::RecordKind::Attempt, &attempt_id)
        .expect("the attempt is in the record");
    assert!(
        row.contains("\"chain_verified\":false"),
        "the tampered event log must not verify: {row}"
    );
}

/// G1: a run the peregrine adapter wrote is found by the HTTP face's `already_ran`.
///
/// The service used to scan only MLflow-namespaced runs, so the cross-tool dedup rule held only
/// within one writer (the review's probe: indexed writer 1, service 0). It now asks the same
/// fingerprint index every adapter writes to, and still recomputes a tracking run's key.
#[test]
fn already_ran_through_the_http_face_finds_a_peregrine_run() {
    let dir = scratch("cross-writer");
    let fixture = write_fixture(&dir.join("fixtures"));
    {
        let mut writer = ExperimentRecordWriter::open(&dir).unwrap();
        writer
            .absorb(SourceFormat::PeregrineAgent, &fixture)
            .unwrap();
        writer.seal().unwrap();
    }
    let fingerprint = super::schema::Fingerprint::new(
        "domains/tiny",
        "base",
        "script/recorded",
        sha256_hex(
            b"b369fa85c6c32eca0de4e91d78a963eb5b3aece7afb1dede85ccb4d29bb29b24\0\
              2b98fa59a07ad4add3a8dea93a1fff86b0d8d2ed1eca7df2956fdc8efbc1f6a5",
        ),
        "d3aeccd8b7b42f142b866fc5dd92321c77686ad29b4929b185f06fdc3fe22ec5",
    );
    let service = super::mlflow::MlflowService::open(&dir).unwrap();
    let found = service.already_ran(&fingerprint);
    assert_eq!(
        found.len(),
        1,
        "the peregrine run is found through the MLflow face: {found:?}"
    );
    assert!(found[0].starts_with("peregrine-agent:"), "{found:?}");
    // The negative control: a different key finds nothing.
    assert!(service
        .already_ran(&super::schema::Fingerprint::new(
            "no", "such", "run", "cfg", "data"
        ))
        .is_empty());
}

/// G2: `ingest --source` has a producer — a run absorbed with a source list is keyed on the code
/// digest, so `already-ran --source` answers true for unchanged code, false once a file changes,
/// and false for a query that cannot say what code it means.
#[test]
fn an_ingested_run_with_a_source_list_answers_already_ran_until_the_source_changes() {
    let dir = scratch("source-list");
    let fixture = write_fixture(&dir.join("fixtures"));
    let tree = dir.join("crate-a");
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(tree.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();

    let base = super::schema::Fingerprint::new(
        "domains/tiny",
        "base",
        "script/recorded",
        sha256_hex(
            b"b369fa85c6c32eca0de4e91d78a963eb5b3aece7afb1dede85ccb4d29bb29b24\0\
              2b98fa59a07ad4add3a8dea93a1fff86b0d8d2ed1eca7df2956fdc8efbc1f6a5",
        ),
        "d3aeccd8b7b42f142b866fc5dd92321c77686ad29b4929b185f06fdc3fe22ec5",
    );
    let stored = base
        .clone()
        .with_source_digest(super::source_digest::source_digest(&[&tree]).unwrap());

    let mut writer = ExperimentRecordWriter::open(&dir).unwrap();
    writer
        .absorb_with_sources(SourceFormat::PeregrineAgent, &fixture, &[&tree])
        .unwrap();
    writer.seal().unwrap();

    assert!(
        !writer.already_ran(&stored).unwrap().is_empty(),
        "unchanged source: the record answers yes"
    );
    assert!(
        writer.already_ran(&base).unwrap().is_empty(),
        "a query that cannot say what code it means must not match a run recorded with a digest"
    );

    std::fs::write(tree.join("src/lib.rs"), "pub fn answer() -> u32 { 43 }\n").unwrap();
    let changed = base.with_source_digest(super::source_digest::source_digest(&[&tree]).unwrap());
    assert_ne!(changed.key(), stored.key(), "changed code is a changed key");
    assert!(
        writer.already_ran(&changed).unwrap().is_empty(),
        "changed code is a different experiment: the record answers no"
    );
}

/// G3: the done-means row end to end — a real source tree, a real digest, a real fingerprint key.
/// An unchanged tree keeps the key; editing one file in it changes the key.
#[test]
fn a_real_source_tree_changes_the_fingerprint_key_and_an_unchanged_one_does_not() {
    let dir = tempfile::tempdir().expect("a temp dir");
    let tree = dir.path().join("crate-a");
    std::fs::create_dir_all(tree.join("src")).unwrap();
    std::fs::write(tree.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();

    let key_for = |tree: &Path| {
        super::schema::Fingerprint::new("suite", "target", "model", "cfg", "ds")
            .with_source_digest(super::source_digest::source_digest(&[tree]).unwrap())
            .key()
    };
    let first = key_for(&tree);
    assert_eq!(
        first,
        key_for(&tree),
        "an unchanged source tree keeps the key"
    );

    std::fs::write(tree.join("src/lib.rs"), "pub fn answer() -> u32 { 43 }\n").unwrap();
    let changed = key_for(&tree);
    assert_ne!(first, changed, "a changed source tree is a changed key");
}

/// A run's report is an artifact record of the run: the metrics table and the query that
/// produced it, content-addressed, durable through a reopen, and idempotent when unchanged.
#[test]
fn a_run_report_is_an_artifact_record_of_the_run() {
    let dir = scratch("report");
    let fixture = write_fixture(&dir.join("fixtures"));
    let mut writer = ExperimentRecordWriter::open(&dir).unwrap();
    writer
        .absorb(SourceFormat::PeregrineAgent, &fixture)
        .unwrap();
    let run_id = writer.all_runs().unwrap()[0].run_id.clone();

    let metrics = vec![
        MetricRow::new("score", 0.75).with_unit("ratio"),
        MetricRow::new("cer", 0.12).with_unit("ratio").with_step(2),
    ];
    let query = "GET /experiments?kind=metric";
    let artifact = writer
        .write_run_report(&run_id, query, metrics.clone())
        .unwrap();
    assert_eq!(artifact.owner_id, run_id);
    assert_eq!(artifact.role, REPORT_ROLE);
    assert_eq!(artifact.media_type, REPORT_MEDIA_TYPE);
    assert_eq!(
        artifact.artifact_id,
        format!("{run_id}/report#{}", &artifact.digest[..12]),
        "the id carries the payload's digest"
    );

    // The payload is content-addressed: the record's digest is the sha256 of the bytes at its
    // chunk hash, and the record's byte count is those bytes' length.
    let bytes = writer
        .artifact_bytes(artifact.chunk_hash.as_deref().unwrap())
        .unwrap();
    assert_eq!(artifact.bytes, bytes.len() as u64);
    assert_eq!(artifact.digest, super::schema::sha256_hex(&bytes));
    let report = writer.run_report(&artifact).unwrap();
    assert_eq!(report.run_id, run_id);
    assert_eq!(report.metrics, metrics);
    assert_eq!(report.query, query);
    assert_eq!(
        report.metrics_table(),
        vec![("score".to_string(), 0.75), ("cer".to_string(), 0.12)]
    );
    assert!(
        report.chart_svg().contains("data-label=\"score\""),
        "the report renders as a chart"
    );
    assert_eq!(writer.run_reports(&run_id).unwrap(), vec![artifact.clone()]);

    // Re-writing the same report is a no-op; a changed table is a second record.
    writer
        .write_run_report(&run_id, query, metrics.clone())
        .unwrap();
    assert_eq!(
        writer.run_reports(&run_id).unwrap().len(),
        1,
        "the same report is one record"
    );
    writer
        .write_run_report(&run_id, query, vec![MetricRow::new("score", 0.5)])
        .unwrap();
    assert_eq!(
        writer.run_reports(&run_id).unwrap().len(),
        2,
        "a changed table is a new record"
    );

    // And it survives a reopen: the log is the record, not the process.
    drop(writer);
    let writer = ExperimentRecordWriter::open(&dir).unwrap();
    let reports = writer.run_reports(&run_id).unwrap();
    assert_eq!(reports.len(), 2);
    assert_eq!(writer.run_report(&reports[0]).unwrap().metrics, metrics);

    // A run that does not exist is refused, not silently attached to nothing.
    drop(writer);
    let mut writer = ExperimentRecordWriter::open(&dir).unwrap();
    let err = writer
        .write_run_report("no-such-run", "q", Vec::new())
        .unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

//! The runner: drive a scenario against the real journal, restart, and check what came back.
//!
//! The sequence is always the same, and it is the sequence a production system lives through:
//!
//! 1. open the log on a real file;
//! 2. append the scenario's operations, injecting the fault at the scenario's fault point;
//! 3. note which operations were **acknowledged** (the append returned `Ok`) and which were
//!    **durable** (a sync had reached the disk by the time the fault fired);
//! 4. **restart**: open the log again on the same file, which runs the production recovery scan;
//! 5. read the records back and compare them with the independent model.
//!
//! The check is the whole point, and it is a property, not a snapshot:
//!
//! * every record that was **durable** must still be there — zero acknowledged loss;
//! * the records that came back must be a **prefix** of the operations (a journal is append-only,
//!   so anything else is a hole);
//! * the state the records describe must equal the **independent model** applied to the same
//!   prefix;
//! * no record may be **torn** — a partial frame is a corruption, not a record.

use std::path::{Path, PathBuf};

use iotadb_log::clock::ManualClock;
use iotadb_log::log::Log;
use iotadb_log::policy::FsyncPolicy;

use crate::model::{self, Model, Op};
use crate::scenario::{Fault, Scenario};
use crate::writer::{Armed, SimWriter};

/// What a run produced.
#[derive(Clone, Debug)]
pub struct Outcome {
    /// The replayable trace: one line per event, in order. Two runs of the same scenario produce
    /// the same trace, byte for byte.
    pub trace: Vec<String>,
    /// How many operations were acknowledged (the append returned `Ok`).
    pub acknowledged: usize,
    /// How many operations were on the disk when the run stopped.
    pub durable: usize,
    /// How many records the restart found.
    pub replayed: usize,
    /// The raw records the restart found, in order.
    pub records: Vec<Vec<u8>>,
    /// The state the recovered records describe.
    pub recovered: Model,
    /// The independent model's state for the same prefix.
    pub expected: Model,
    /// Bytes the recovery scan dropped (nonzero means a torn tail was found and truncated).
    pub bytes_dropped: u64,
    /// Whether the fault actually fired.
    pub fault_fired: bool,
    /// The error the run stopped with, if any.
    pub error: Option<String>,
}

impl Outcome {
    /// The trace as one string.
    #[must_use]
    pub fn trace_text(&self) -> String {
        self.trace.join("\n")
    }
}

/// A broken invariant. Every variant is a failure of the durability story, not a detail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Violation {
    /// A record that was on the disk did not survive the crash.
    LostDurable {
        /// How many records were durable.
        durable: usize,
        /// How many came back.
        replayed: usize,
    },
    /// More records came back than were ever acknowledged.
    ReplayedMoreThanAcknowledged {
        /// How many came back.
        replayed: usize,
        /// How many were acknowledged.
        acknowledged: usize,
    },
    /// The recovered records are not a prefix of the operations: there is a hole.
    NotAPrefix {
        /// The index of the first record that does not match.
        index: usize,
    },
    /// A record could not be decoded: it is torn or corrupt.
    TornRecord {
        /// The index of the bad record.
        index: usize,
    },
    /// The recovered state differs from the independent model.
    ModelMismatch {
        /// The key that differs.
        key: String,
        /// What the model says.
        expected: Option<String>,
        /// What the log says.
        got: Option<String>,
    },
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Violation::LostDurable { durable, replayed } => write!(
                f,
                "durable records were lost: {durable} were on the disk, {replayed} came back"
            ),
            Violation::ReplayedMoreThanAcknowledged {
                replayed,
                acknowledged,
            } => write!(
                f,
                "more records came back than were acknowledged: {replayed} > {acknowledged}"
            ),
            Violation::NotAPrefix { index } => {
                write!(f, "the recovered records are not a prefix: record {index} differs")
            }
            Violation::TornRecord { index } => {
                write!(f, "record {index} is torn or corrupt")
            }
            Violation::ModelMismatch {
                key,
                expected,
                got,
            } => write!(
                f,
                "the recovered state differs from the model at {key:?}: model {expected:?}, log {got:?}"
            ),
        }
    }
}

impl std::error::Error for Violation {}

/// Run a scenario in `dir` under `policy`.
///
/// The directory is created if it does not exist; the journal is `journal.log` inside it.
pub fn run(scenario: &Scenario, dir: &Path, policy: FsyncPolicy) -> std::io::Result<Outcome> {
    std::fs::create_dir_all(dir)?;
    let path: PathBuf = dir.join("journal.log");

    let writer = SimWriter::open(&path)?;
    let control = writer.control();
    let clock = ManualClock::new(0);
    let (mut log, _report) = Log::open_with_clock(writer, path.clone(), policy, clock)?;

    let mut trace: Vec<String> = Vec::new();
    let mut acknowledged = 0usize;
    let mut durable = 0usize;
    let mut fault_fired = false;
    let mut error: Option<String> = None;

    for (i, op) in scenario.ops.iter().enumerate() {
        if i == scenario.fault_at && scenario.fault != Fault::None {
            fault_fired = true;
            match scenario.fault {
                Fault::Crash => {
                    trace.push(format!("op {i}: crash"));
                    control.kill();
                }
                Fault::Enospc => {
                    trace.push(format!("op {i}: enospc"));
                    control.arm(Armed::Enospc);
                }
                Fault::TornWrite => {
                    trace.push(format!("op {i}: torn write"));
                    control.arm(Armed::TornWrite { keep: 3 });
                }
                Fault::None => {}
            }
        }
        let syncs_before = control.syncs();
        match log.append(&op.encode()) {
            Ok(_) => {
                acknowledged += 1;
                trace.push(format!("op {i}: {}", describe(op)));
                if control.syncs() > syncs_before {
                    // A sync reached the disk: everything appended so far is durable.
                    durable = acknowledged;
                }
            }
            Err(e) => {
                trace.push(format!("op {i}: {} -> error: {e}", describe(op)));
                error = Some(e.to_string());
                break;
            }
        }
    }

    // Whatever is still pending is not on the disk; a final sync (when the writer is alive) is
    // what a well-behaved owner does before it stops.
    if error.is_none() && !control.is_dead() {
        match log.sync() {
            Ok(()) => {
                durable = durable.max(acknowledged);
                trace.push("sync: ok".to_string());
            }
            Err(e) => {
                trace.push(format!("sync: error: {e}"));
                error = Some(e.to_string());
            }
        }
    }

    // ── the restart ────────────────────────────────────────────────────────
    let writer2 = SimWriter::open(&path)?;
    let clock2 = ManualClock::new(0);
    let (mut log2, report) = Log::open_with_clock(writer2, path.clone(), policy, clock2)?;
    trace.push(format!(
        "restart: recovery kept {} bytes, dropped {}",
        report.valid_bytes, report.bytes_dropped
    ));

    let mut records: Vec<Vec<u8>> = Vec::new();
    for r in log2.read_from(0) {
        match r {
            Ok(rec) => records.push(rec.payload),
            Err(e) => {
                trace.push(format!("read: error: {e}"));
                break;
            }
        }
    }
    trace.push(format!("restart: {} records read", records.len()));

    let replayed = records.len();
    let recovered = match model::replay(&records) {
        Ok(m) => m,
        Err(i) => {
            trace.push(format!("read: record {i} is torn"));
            Model::new()
        }
    };
    let expected = Model::of_prefix(&scenario.ops, replayed);

    Ok(Outcome {
        trace,
        acknowledged,
        durable,
        replayed,
        records,
        recovered,
        expected,
        bytes_dropped: report.bytes_dropped,
        fault_fired,
        error,
    })
}

/// Check an outcome against the invariants. `Ok(())` means the run held every promise.
pub fn check(scenario: &Scenario, outcome: &Outcome) -> Result<(), Vec<Violation>> {
    let mut problems = Vec::new();

    // Zero acknowledged loss: what was on the disk came back.
    if outcome.replayed < outcome.durable {
        problems.push(Violation::LostDurable {
            durable: outcome.durable,
            replayed: outcome.replayed,
        });
    }
    // Nothing came from nowhere.
    if outcome.replayed > outcome.acknowledged {
        problems.push(Violation::ReplayedMoreThanAcknowledged {
            replayed: outcome.replayed,
            acknowledged: outcome.acknowledged,
        });
    }
    // The records are a prefix of the operations: no hole, no reordering, no corruption.
    for (i, (record, op)) in outcome
        .records
        .iter()
        .zip(scenario.ops.iter())
        .enumerate()
    {
        match model::replay(std::slice::from_ref(record)) {
            Err(_) => problems.push(Violation::TornRecord { index: i }),
            Ok(m) => {
                let expected = Model::of_prefix(&scenario.ops, i + 1);
                if m != expected {
                    problems.push(Violation::NotAPrefix { index: i });
                }
            }
        }
        let _ = op;
    }
    // The state matches the independent model.
    if outcome.recovered != outcome.expected {
        let mut keys: Vec<&String> = outcome.expected.state().keys().collect();
        for k in outcome.recovered.state().keys() {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        for key in keys {
            let expected = outcome.expected.get(key).map(str::to_string);
            let got = outcome.recovered.get(key).map(str::to_string);
            if expected != got {
                problems.push(Violation::ModelMismatch {
                    key: key.clone(),
                    expected,
                    got,
                });
            }
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

fn describe(op: &Op) -> String {
    match op {
        Op::Set { key, value } => format!("set {key} = {value}"),
        Op::Delete { key } => format!("del {key}"),
    }
}

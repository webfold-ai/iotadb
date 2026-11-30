//! Keeping the smallest failing case.
//!
//! A failing seed is only useful if it can be reduced to the *smallest* case that still fails:
//! a 200-operation trace that fails says little, a 3-operation trace that fails says exactly
//! where the bug is. This is delta debugging — remove parts of the case while the failure
//! survives — and it is deterministic, so the reduced case is a stable artefact.
//!
//! The reduced case is written to a plain-text file that names the seed and lists the
//! operations, so it can be committed, reviewed and replayed by someone else.

use std::path::{Path, PathBuf};

use crate::model::Op;
use crate::scenario::{Fault, Scenario};

/// The header of a minimised-failure file.
pub const HEADER: &str = "# iotadb-sim minimised failing seed";

/// Reduce `scenario` to a smaller scenario that still fails.
///
/// `fails` is the predicate: it must return `true` for a scenario that still reproduces the
/// problem. The reduction is greedy and deterministic: operations are removed one at a time,
/// from the front, and the first removal that keeps the failure is kept.
pub fn minimize(scenario: &Scenario, fails: impl Fn(&Scenario) -> bool) -> Scenario {
    let mut best = scenario.clone();
    loop {
        let mut improved = false;
        for i in 0..best.ops.len() {
            let mut ops = best.ops.clone();
            ops.remove(i);
            // The fault point moves with the operations it precedes.
            let fault_at = if i < best.fault_at {
                best.fault_at - 1
            } else {
                best.fault_at
            };
            let candidate = Scenario {
                seed: best.seed,
                ops,
                fault: best.fault,
                fault_at,
            };
            if fails(&candidate) {
                best = candidate;
                improved = true;
                break;
            }
        }
        if !improved {
            return best;
        }
    }
}

/// Write a minimised failing case to `dir` as `seed-<seed>.txt`.
///
/// The file is plain text so that a diff shows exactly what the reduction removed.
pub fn write_failure(dir: &Path, scenario: &Scenario, note: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(format!("seed-{}.txt", scenario.seed));
    let mut text = String::new();
    text.push_str(HEADER);
    text.push('\n');
    if !note.is_empty() {
        text.push_str(&format!("# {note}\n"));
    }
    text.push_str(&format!("seed={}\n", scenario.seed));
    text.push_str(&format!("fault={}\n", scenario.fault.as_str()));
    text.push_str(&format!("fault_at={}\n", scenario.fault_at));
    for op in &scenario.ops {
        match op {
            Op::Set { key, value } => text.push_str(&format!("op=S\t{key}\t{value}\n")),
            Op::Delete { key } => text.push_str(&format!("op=D\t{key}\n")),
        }
    }
    std::fs::write(&path, text)?;
    Ok(path)
}

/// Read a minimised-failure file back.
///
/// Returns `None` when the text is not a failure file (a missing header, a missing seed, an
/// unknown fault) — the caller then knows the file is not one of ours rather than silently
/// running an empty scenario.
#[must_use]
pub fn parse_failure(text: &str) -> Option<Scenario> {
    let mut lines = text.lines();
    if lines.next()?.trim() != HEADER {
        return None;
    }
    let mut seed: Option<u64> = None;
    let mut fault = Fault::None;
    let mut fault_at = 0usize;
    let mut ops: Vec<Op> = Vec::new();
    for line in lines {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("seed=") {
            seed = rest.trim().parse().ok();
        } else if let Some(rest) = line.strip_prefix("fault=") {
            fault = match rest.trim() {
                "none" => Fault::None,
                "crash" => Fault::Crash,
                "enospc" => Fault::Enospc,
                "torn-write" => Fault::TornWrite,
                _ => return None,
            };
        } else if let Some(rest) = line.strip_prefix("fault_at=") {
            fault_at = rest.trim().parse().ok()?;
        } else if let Some(rest) = line.strip_prefix("op=") {
            // The file's lines were split on the newline, so the record's own newline has to go
            // back before it can be decoded.
            let mut record = rest.to_string();
            record.push('\n');
            let op = Op::decode(record.as_bytes())?;
            ops.push(op);
        } else {
            return None;
        }
    }
    Some(Scenario {
        seed: seed?,
        ops,
        fault,
        fault_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scenario(n: usize) -> Scenario {
        Scenario {
            seed: 5,
            ops: (0..n)
                .map(|i| Op::Set {
                    key: format!("k{i}"),
                    value: format!("v{i}"),
                })
                .collect(),
            fault: Fault::Crash,
            fault_at: n / 2,
        }
    }

    #[test]
    fn the_reduction_keeps_the_failure() {
        // "fails" when the scenario has more than 3 operations.
        let s = scenario(10);
        let reduced = minimize(&s, |c| c.ops.len() > 3);
        assert_eq!(reduced.ops.len(), 4);
        assert!(reduced.ops.len() < s.ops.len());
    }

    #[test]
    fn the_reduction_never_invents_a_failure() {
        let s = scenario(10);
        let reduced = minimize(&s, |c| c.ops.len() > 3);
        assert!(reduced.ops.len() > 3, "the reduced case still fails");
    }

    #[test]
    fn a_case_that_never_fails_is_left_alone() {
        let s = scenario(6);
        let reduced = minimize(&s, |_| false);
        assert_eq!(reduced.ops.len(), s.ops.len());
    }

    #[test]
    fn the_fault_point_follows_the_operations() {
        let s = scenario(10);
        let reduced = minimize(&s, |c| c.ops.len() > 3);
        assert!(reduced.fault_at <= reduced.ops.len());
    }

    #[test]
    fn a_failure_file_round_trips() {
        let s = scenario(4);
        let dir = tempfile::tempdir().expect("tempdir");
        let path = write_failure(dir.path(), &s, "a note").expect("write");
        let text = std::fs::read_to_string(&path).expect("read");
        let back = parse_failure(&text).expect("parse");
        assert_eq!(back.seed, s.seed);
        assert_eq!(back.ops, s.ops);
        assert_eq!(back.fault, s.fault);
        assert_eq!(back.fault_at, s.fault_at);
    }

    #[test]
    fn a_file_that_is_not_a_failure_file_is_refused() {
        assert!(parse_failure("hello\n").is_none());
        assert!(parse_failure("# iotadb-sim minimised failing seed\nseed=x\n").is_none());
    }
}

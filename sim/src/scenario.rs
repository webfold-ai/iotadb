//! The scenario: a seeded list of operations and the fault that fires during them.
//!
//! A scenario is fully determined by its [`Spec`]. Two runs of the same spec produce the same
//! operations, in the same order, with the fault at the same place — on any machine. That is
//! what makes a seed a piece of evidence: it can be written down, committed and replayed.

use crate::model::Op;
use crate::prng::Rng;

/// The kind of fault the simulation injects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// No fault: the log is written and read back cleanly.
    None,
    /// The process dies at the fault point. Bytes that were written but not fsynced are lost;
    /// bytes that were fsynced survive.
    Crash,
    /// The disk fills at the fault point: the write is refused with `ENOSPC`.
    Enospc,
    /// A flush is cut short at the fault point: only part of the pending bytes reach the file,
    /// so the file ends with a torn frame.
    TornWrite,
}

impl Fault {
    /// The name used in traces and in the minimised-seed files.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Fault::None => "none",
            Fault::Crash => "crash",
            Fault::Enospc => "enospc",
            Fault::TornWrite => "torn-write",
        }
    }
}

/// What to run.
#[derive(Clone, Debug)]
pub struct Spec {
    /// The seed. Everything else is derived from it.
    pub seed: u64,
    /// How many operations to generate.
    pub ops: usize,
    /// How many distinct keys the operations touch.
    pub keys: usize,
    /// The fault to inject.
    pub fault: Fault,
    /// Where the fault fires. `None` means "derive it from the seed".
    pub fault_at: Option<usize>,
    /// The probability that an operation is a delete rather than a set (in percent).
    pub delete_percent: u64,
}

impl Spec {
    /// A spec with no fault: `ops` sets over `keys` keys.
    #[must_use]
    pub fn clean(seed: u64, ops: usize, keys: usize) -> Spec {
        Spec {
            seed,
            ops,
            keys,
            fault: Fault::None,
            fault_at: None,
            delete_percent: 20,
        }
    }

    /// The same spec with a fault.
    #[must_use]
    pub fn with_fault(mut self, fault: Fault, at: Option<usize>) -> Spec {
        self.fault = fault;
        self.fault_at = at;
        self
    }
}

/// A generated scenario: the operations and where the fault fires.
#[derive(Clone, Debug)]
pub struct Scenario {
    /// The seed this scenario came from.
    pub seed: u64,
    /// The operations, in order.
    pub ops: Vec<Op>,
    /// The fault.
    pub fault: Fault,
    /// The operation index the fault fires at (the fault fires *before* that operation is
    /// appended). `ops.len()` means "after the last operation".
    pub fault_at: usize,
}

impl Scenario {
    /// Generate a scenario from a spec.
    #[must_use]
    pub fn generate(spec: &Spec) -> Scenario {
        let mut rng = Rng::new(spec.seed);
        let mut ops = Vec::with_capacity(spec.ops);
        for _ in 0..spec.ops {
            let key = format!("key{:04}", rng.below(spec.keys.max(1) as u64));
            let is_delete = rng.chance(spec.delete_percent, 100);
            let op = if is_delete {
                Op::Delete { key }
            } else {
                // A short, single-line, tab-free value: the `.kvlog` text format has no escape
                // for a tab or a newline, so the generator stays inside what the format can
                // carry rather than inventing an encoding the store does not have.
                let len = 1 + rng.below(16);
                let value: String = (0..len)
                    .map(|j| {
                        let c = b'a' + ((rng.below(26) as u8) + (j % 26) as u8) % 26;
                        c as char
                    })
                    .collect();
                Op::Set { key, value }
            };
            ops.push(op);
        }
        let fault_at = spec.fault_at.unwrap_or_else(|| {
            if spec.ops == 0 {
                0
            } else {
                rng.below(spec.ops as u64) as usize
            }
        });
        Scenario {
            seed: spec.seed,
            ops,
            fault: spec.fault,
            fault_at,
        }
    }

    /// A one-line description, for a trace header and for a minimised-seed file.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "seed={} ops={} fault={} at={}",
            self.seed,
            self.ops.len(),
            self.fault.as_str(),
            self.fault_at
        )
    }

    /// The same scenario with a different operation list (used by the minimiser).
    #[must_use]
    pub fn with_ops(&self, ops: Vec<Op>) -> Scenario {
        Scenario {
            seed: self.seed,
            ops,
            fault: self.fault,
            fault_at: self.fault_at,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_spec_generates_the_same_scenario() {
        let spec = Spec::clean(1234, 50, 8).with_fault(Fault::Crash, None);
        let a = Scenario::generate(&spec);
        let b = Scenario::generate(&spec);
        assert_eq!(a.ops, b.ops);
        assert_eq!(a.fault_at, b.fault_at);
        assert_eq!(a.describe(), b.describe());
    }

    #[test]
    fn different_seeds_generate_different_scenarios() {
        let a = Scenario::generate(&Spec::clean(1, 50, 8));
        let b = Scenario::generate(&Spec::clean(2, 50, 8));
        assert_ne!(a.ops, b.ops);
    }

    #[test]
    fn every_operation_encodes_to_a_readable_record() {
        let s = Scenario::generate(&Spec::clean(9, 40, 5));
        for op in &s.ops {
            assert_eq!(Op::decode(&op.encode()), Some(op.clone()));
        }
    }

    #[test]
    fn the_fault_point_is_inside_the_operation_range() {
        for seed in 0..50 {
            let spec = Spec::clean(seed, 20, 4).with_fault(Fault::Crash, None);
            let s = Scenario::generate(&spec);
            assert!(s.fault_at <= s.ops.len(), "seed {seed}");
        }
    }
}

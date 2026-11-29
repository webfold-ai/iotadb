//! `iotadb-sim` — the deterministic simulation for iotaDB's durable paths.
//!
//! # What this is
//!
//! A seeded, replayable harness that drives iotaDB's real journal (`iotadb-log`) through the
//! failures a production system actually has — a crash, a full disk, a torn write — and then
//! **restarts** it and checks that what came back is exactly what the durability rules promise.
//!
//! It exists because "the log has a CRC and an fsync policy" is a claim, and the claim needs an
//! adversary. The adversary here is a seed.
//!
//! # The five pieces
//!
//! | piece | what it is |
//! |---|---|
//! | [`prng`] | a dependency-free deterministic generator, so a seed reproduces exactly |
//! | [`scenario`] | the seeded operations and the fault that fires during them |
//! | [`writer`] | a real file with a pending buffer, into which the power failures are injected |
//! | [`model`] | the **independent** state model the recovered journal is checked against |
//! | [`runner`] | the run: append, fault, restart, read back, compare |
//! | [`minimize`] | delta debugging, so a failing seed shrinks to the smallest case that still fails |
//!
//! # What it checks
//!
//! * **zero acknowledged loss** — a record that reached the disk comes back after a crash;
//! * **prefix property** — the recovered records are a prefix of the operations: no hole, no
//!   reordering;
//! * **torn-write recovery** — a file that ends mid-frame is truncated to the longest valid
//!   prefix, and the truncation is reported;
//! * **ENOSPC** — the write is refused, the error is reported, and the log stays readable;
//! * **the independent model** — the state the journal describes equals the state an
//!   independently written model says it should;
//! * **determinism** — the same seed produces the same trace, byte for byte, twice.
//!
//! # What it does not do
//!
//! It does not test the *whole* server: the faces, the authentication and the cluster are tested
//! where they live. This is the durability layer's own harness, and it drives the production
//! journal rather than a copy of it.
//!
//! # Example
//!
//! ```no_run
//! use iotadb_log::policy::FsyncPolicy;
//! use iotadb_sim::prelude::*;
//!
//! let scenario = Scenario::generate(
//!     &Spec::clean(42, 100, 16).with_fault(Fault::Crash, None),
//! );
//! let dir = std::env::temp_dir().join("iotadb-sim-example");
//! let outcome = iotadb_sim::runner::run(&scenario, &dir, FsyncPolicy::EveryRecord)?;
//! iotadb_sim::runner::check(&scenario, &outcome).expect("the invariants hold");
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#![deny(missing_docs)]

pub mod minimize;
pub mod model;
pub mod prng;
pub mod runner;
pub mod scenario;
pub mod writer;

/// The names a caller usually wants at once.
pub mod prelude {
    pub use crate::minimize::{minimize, parse_failure, write_failure};
    pub use crate::model::{Model, Op};
    pub use crate::prng::{seed_from_name, Rng};
    pub use crate::runner::{check, run, Outcome, Violation};
    pub use crate::scenario::{Fault, Scenario, Spec};
    pub use crate::writer::{Armed, ControlHandle, SimWriter};
}

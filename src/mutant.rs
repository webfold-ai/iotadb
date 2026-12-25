//! Run-time mutation switches for the durability tests: **one build serves every mutant**.
//!
//! A mutation control proves a test can fail for the right reason: the test runs once on the real code (must pass) and
//! once with a named defect switched on (must fail). The defect is selected at run time by `IOTADB_MUTANT=<name>`, read only
//! when the `mutants` cargo feature is enabled; without the feature [`active`] is a constant `false` and the call sites
//! compile to nothing. Enabling the feature without debug assertions is a compile error, so a build that carries a mutant
//! switch cannot be a release build.
//!
//! Names in use: `s3-skip-seal`, `s3-union-refs` (src/s3.rs), `resp-accept-fatal` (src/resp.rs:
//! the historical accept-error defect, so the accept-resilience row has a control that fails),
//! `ledger-skip-uncited`, `gate-ignore-failed` (src/memory/citation_ledger.rs: a ledger that keeps
//! only what was cited, and a gate that looks past failed assertions).

#[cfg(all(feature = "mutants", not(debug_assertions)))]
compile_error!("the `mutants` feature is for debug test builds only: it must not be enabled with debug assertions off");

/// Whether the mutant `name` is switched on for this process.
#[cfg(feature = "mutants")]
#[must_use]
pub fn active(name: &str) -> bool {
    std::env::var("IOTADB_MUTANT")
        .map(|v| v == name)
        .unwrap_or(false)
}

/// Without the `mutants` feature no mutant is ever active.
#[cfg(not(feature = "mutants"))]
#[must_use]
#[inline(always)]
pub const fn active(_name: &str) -> bool {
    false
}

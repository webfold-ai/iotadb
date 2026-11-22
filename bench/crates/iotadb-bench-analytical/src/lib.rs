//! `iotadb-bench-analytical` — analytical-DB incumbent comparisons.
//!
//! Sister crate to `hashtrinity-bench-h2h`. The difference: hashtrinity
//! benches compare the substrate (CoordMap, FreqMap, etc.) against map
//! libraries; this crate compares the analytical primitives iotadb
//! exposes (cold-scan GROUP BY, hash JOIN, GROUP BY, graph face) against
//! the actual database incumbents — DuckDB and ClickHouse in
//! particular — on the clickbench workload shape.
//!
//! The examples under `examples/` are direct ports of the
//! autofold/hashtrinity/examples/ cold_scan / groupby / join / tabular_bench
//! files, renamed so it's clear which side they live on:
//!
//!   * `cold_scan_clickhouse.rs`  — clickbench SUM(val) GROUP BY region
//!                                  (the cold-scan GROUP BY that was the
//!                                  one losing metric in 2026-06-19, won
//!                                  5.1× over DuckDB + 13× over ClickHouse
//!                                  after the parallel-coord + mmap fix)
//!   * `groupby_clickhouse.rs`    — clickbench GROUP BY primitive
//!                                  (ours vs hashbrown + ClickHouse binary
//!                                  via groupby-clickhouse.sh)
//!   * `join_hash.rs`             — hash JOIN build + probe (ours vs
//!                                  hashbrown, the building block of
//!                                  every relational JOIN)
//!   * `graph_face_classifier.rs` — Tabular.lean graph face (the Web
//!                                  sweep + Consensus path) vs raw
//!                                  HashMap label propagation

#![forbid(unsafe_code)]

/// The class of analytical incumbent this crate measures against.
/// `hashbrown` is the structural baseline (every database's per-tuple
/// hash cost); `clickhouse` and `duckdb` are real engines, queried
/// via their TCP wire protocol or binary, run by the shell scripts
/// in `scripts/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnalyticalIncumbent {
    /// `std::collections::HashMap` (Rust stdlib)
    StdHashMap,
    /// `hashbrown` (SwissTable)
    Hashbrown,
    /// `clickhouse` binary (run via shell harness)
    ClickHouse,
    /// `duckdb` binary (run via shell harness)
    DuckDb,
    /// `postgres` server (run via docker compose)
    Postgres,
}

impl AnalyticalIncumbent {
    pub fn label(&self) -> &'static str {
        match self {
            Self::StdHashMap => "std_hashmap",
            Self::Hashbrown => "hashbrown",
            Self::ClickHouse => "clickhouse",
            Self::DuckDb => "duckdb",
            Self::Postgres => "postgres",
        }
    }

    /// Whether the incumbent is currently reachable on this box.
    /// In-process Rust crates (hashbrown, std) are always reachable;
    /// the database binaries are probed by `which`.
    pub fn available(&self) -> bool {
        match self {
            Self::StdHashMap | Self::Hashbrown => true,
            Self::ClickHouse => which("clickhouse").is_some(),
            Self::DuckDb => which("duckdb").is_some(),
            Self::Postgres => std::env::var("POSTGRES_URL").is_ok(),
        }
    }
}

/// Probe whether a binary is at $PATH.
pub fn which(bin: &str) -> Option<String> {
    let out = std::process::Command::new("which").arg(bin).output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else { None }
}

/// A workload description used by both sides (ours + incumbent).
#[derive(Clone, Debug)]
pub struct AnalyticalWorkload {
    pub label: String,
    pub n_rows: usize,
    pub n_cols: usize,
    pub bytes_per_row: usize,
}

impl AnalyticalWorkload {
    pub fn cold_scan(n: usize, groups: usize) -> Self {
        Self { label: format!("cold_scan_n{n}_g{groups}"),
               n_rows: n, n_cols: 2, bytes_per_row: 16 }
    }
    pub fn groupby(n: usize, card: usize) -> Self {
        Self { label: format!("groupby_n{n}_card{card}"),
               n_rows: n, n_cols: 1, bytes_per_row: 8 }
    }
    pub fn join(build: usize, probe: usize) -> Self {
        Self { label: format!("join_b{build}_p{probe}"),
               n_rows: probe, n_cols: 1, bytes_per_row: 8 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incumbent_label_is_file_safe() {
        assert_eq!(AnalyticalIncumbent::StdHashMap.label(), "std_hashmap");
        assert_eq!(AnalyticalIncumbent::ClickHouse.label(), "clickhouse");
    }

    #[test]
    fn incumbent_in_process_always_available() {
        assert!(AnalyticalIncumbent::StdHashMap.available());
        assert!(AnalyticalIncumbent::Hashbrown.available());
    }

    #[test]
    fn which_finds_existing_bin() {
        assert!(which("sh").is_some());
    }
}

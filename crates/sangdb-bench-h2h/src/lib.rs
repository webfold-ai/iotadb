//! `sangdb-bench-h2h` — head-to-head benches for sangdb against the
//! databases it covers: DuckDB / ClickHouse (SQL/columnar), Postgres
//! (wire protocol), Redis (RESP2), Kafka (partition log), S3 (chunk
//! seal/open), HuggingFace embeddings + vector search.
//!
//! Every bench follows the same shape:
//! 1. The workload is described once, in plain terms, on `Workload::label`.
//! 2. Both engines run the same workload on the same input shape.
//! 3. The output is `BenchResult` from sangdb-bench-core, with the
//!    `competing_log` field left empty (incumbents don't speak our
//!    cell-CRDT protocol — they only mirror the read/write workload).
//!
//! Servers (sangdb-server, postgres, redis, kafka, S3 mock, etc) are
//! detected at bench time. If an incumbent binary is missing, the bench
//! emits a "skipped — install postgres at $PATH" placeholder so the
//! comparison still runs the sangdb side and a reviewer can see what
//! WOULD have been measured.

#![forbid(unsafe_code)]

use sangdb_bench_core::{BenchResult, Manifest, Sample, ScenarioSpec, Surface};
use std::process::Command;
use std::time::Instant;

/// The class of incumbent we want to compare against. Each maps to an
/// optional dep / external binary check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Incumbent {
    /// `duckdb` crate (bundled libduckdb)
    DuckDb,
    /// `clickhouse-rs` (talks ClickHouse TCP wire)
    ClickHouse,
    /// `tokio-postgres`
    Postgres,
    /// `redis` (talks RESP2)
    Redis,
    /// `rdkafka` (talks Kafka wire)
    Kafka,
    /// `aws-sdk-s3` (talks S3 REST)
    S3,
    /// `hnsw_rs` (in-process vector index — HuggingFace's ANN of choice
    /// once you have embeddings)
    Hnsw,
}

impl Incumbent {
    /// Env var that names the server (if the incumbent is a client-only lib).
    pub fn env_url(&self) -> &'static str {
        match self {
            Self::DuckDb => "DUCKDB_URL",       // file path or ":memory:"
            Self::ClickHouse => "CLICKHOUSE_URL", // tcp://host:port
            Self::Postgres => "POSTGRES_URL",     // postgres://user:pass@host:port/db
            Self::Redis => "REDIS_URL",           // redis://host:port/db
            Self::Kafka => "KAFKA_BROKERS",       // host:port
            Self::S3 => "AWS_S3_ENDPOINT",        // https://s3.region.amazonaws.com
            Self::Hnsw => "HNSW_PATH",            // unused — in-process
        }
    }

    /// A short label used in result filenames + manifest rows.
    pub fn label(&self) -> &'static str {
        match self {
            Self::DuckDb => "duckdb",
            Self::ClickHouse => "clickhouse",
            Self::Postgres => "postgres",
            Self::Redis => "redis",
            Self::Kafka => "kafka",
            Self::S3 => "s3",
            Self::Hnsw => "hnsw",
        }
    }

    /// Probe whether the incumbent is reachable for THIS run.
    /// DuckDB/Hnsw are in-process — always reachable. ClickHouse / Postgres
    /// / Redis / Kafka / S3 require a server.
    pub fn available(&self) -> bool {
        match self {
            Self::DuckDb | Self::Hnsw => true,
            Self::ClickHouse => std::env::var(self.env_url()).is_ok(),
            Self::Postgres => std::env::var(self.env_url()).is_ok(),
            Self::Redis => std::env::var(self.env_url()).is_ok(),
            Self::Kafka => std::env::var(self.env_url()).is_ok(),
            Self::S3 => std::env::var(self.env_url()).is_ok()
                && std::env::var("AWS_ACCESS_KEY_ID").is_ok(),
        }
    }
}

/// A workload describes the operation both engines perform, so the
/// comparison is apples-to-apples.
#[derive(Clone, Debug)]
pub struct Workload {
    pub label: String,
    pub n_rows: usize,
    pub n_cols: usize,
    /// Total bytes the workload touches. Used for throughput reporting.
    pub bytes_touched: u64,
}

impl Workload {
    pub fn key_value_lookup(n: usize) -> Self {
        Self {
            label: "kv_lookup".into(),
            n_rows: n,
            n_cols: 1,
            bytes_touched: (n as u64) * 64, // 64-byte value avg
        }
    }
    pub fn sql_filter(n_rows: usize, n_cols: usize) -> Self {
        Self {
            label: format!("sql_filter_{n_cols}cols"),
            n_rows,
            n_cols,
            bytes_touched: (n_rows as u64) * (n_cols as u64) * 8,
        }
    }
    pub fn vector_topk(n: usize, dim: usize, k: usize) -> Self {
        Self {
            label: format!("vector_topk_k{k}_d{dim}"),
            n_rows: n,
            n_cols: dim,
            bytes_touched: (n as u64) * (dim as u64) * 4,
        }
    }
    pub fn log_append(n: usize) -> Self {
        Self {
            label: "log_append".into(),
            n_rows: n,
            n_cols: 1,
            bytes_touched: (n as u64) * 256, // 256-byte payload avg
        }
    }
    pub fn object_put_get(n: usize, size: usize) -> Self {
        Self {
            label: format!("object_put_get_{size}"),
            n_rows: n,
            n_cols: 1,
            bytes_touched: (n as u64) * (size as u64),
        }
    }
}

/// One measurement on one engine.
#[derive(Clone, Debug)]
pub struct H2hSample {
    pub engine: String, // "sangdb", "duckdb", etc.
    pub workload: String,
    pub elapsed_ns: u128,
    pub bytes: u64,
    pub ok: bool,
    pub err: Option<String>,
}

/// Run a closure many times and aggregate. The closure's return type is
/// the side-effect result we want to keep alive (so the compiler can't
/// dead-code-eliminate the bench); we only time the closure.
pub fn time_n<F, R>(n: usize, mut f: F) -> (Vec<u128>, R)
where
    F: FnMut(usize) -> R,
{
    let mut samples = Vec::with_capacity(n);
    let mut last: Option<R> = None;
    for i in 0..n {
        let start = Instant::now();
        let r = f(i);
        samples.push(start.elapsed().as_nanos());
        last = Some(r);
    }
    (samples, last.expect("at least one iteration"))
}

/// Aggregate `samples` into a `BenchResult`. `scenario_name` is appended
/// with `engine` so `summary.md` has both rows per scenario.
pub fn aggregate(
    manifest: &Manifest,
    workload: &Workload,
    engine: &str,
    samples: &[u128],
    bytes: u64,
    ok: bool,
    err: Option<&str>,
) -> BenchResult {
    let n = samples.len();
    let f64s: Vec<f64> = samples.iter().map(|x| *x as f64).collect();
    let sorted: Vec<f64> = {
        let mut v = f64s.clone();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        v
    };
    let min = *sorted.first().unwrap_or(&0.0);
    let max = *sorted.last().unwrap_or(&0.0);
    let mean = f64s.iter().sum::<f64>() / n.max(1) as f64;
    let median = sorted.get(n / 2).copied().unwrap_or(0.0);
    let p95 = sorted.get((n * 95) / 100).copied().unwrap_or(max);
    let p99 = sorted.get((n * 99) / 100).copied().unwrap_or(max);
    let stddev = (f64s.iter()
        .map(|x| (x - mean).powi(2)).sum::<f64>()
        / n.max(1) as f64).sqrt();

    let samples: Vec<Sample> = (0..n).map(|i| Sample {
        kind: "time".into(),
        value: samples[i] as f64,
        unit: "ns".into(),
        iteration: Some(i),
    }).collect();
    let _ = samples; // not serialized in this minimal v1; we keep raw f64s in summary.

    BenchResult {
        manifest: manifest.clone(),
        scenario: ScenarioSpec {
            name: format!("{}/{}", workload.label, engine),
            n: workload.n_rows,
            warmup_ms: 0,
            measurement_ms: 0,
            notes: if ok { None } else { err.map(String::from) },
        },
        summary: sangdb_bench_core::Summary {
            kind: "time".into(),
            unit: "ns".into(),
            min, mean, median, p95, p99, stddev,
            n,
            crdt_property_held: None,
        },
        competing_log: None,
        schema_version: 1,
    }
}

/// Try a server URL by issuing a TCP connect. Used as the live check
/// before launching the bench against an incumbent.
pub fn tcp_open(host: &str, port: u16, timeout_ms: u64) -> std::io::Result<()> {
    use std::net::ToSocketAddrs;
    use std::time::Duration;
    let addr = (host, port).to_socket_addrs()?.next().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "no socket addr")
    })?;
    let sock = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(timeout_ms))?;
    drop(sock);
    Ok(())
}

/// Probe whether a binary is at $PATH (used for server-side checks —
/// the bench itself doesn't shell out, but reviewer auditing does).
pub fn which(bin: &str) -> Option<String> {
    let output = Command::new("which").arg(bin).output().ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_n_records_n_samples() {
        let (samples, _) = time_n(50, |i| i + 1);
        assert_eq!(samples.len(), 50);
    }

    #[test]
    fn tcp_open_refuses_unbound_port() {
        // Port 1 is reserved — should fail.
        let r = tcp_open("127.0.0.1", 1, 200);
        assert!(r.is_err());
    }

    #[test]
    fn which_finds_existing_bin() {
        // sh is everywhere on linux
        assert!(which("sh").is_some());
    }

    #[test]
    fn incumbent_env_url_is_set() {
        assert!(!Incumbent::Postgres.env_url().is_empty());
        assert_eq!(Incumbent::Postgres.env_url(), "POSTGRES_URL");
    }
}

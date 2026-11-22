//! `iotadb-bench-store` — exercise the hashtrinity Table-backed Store.
//! The `Table<K, V>` shape is the bloom filter's accumulator monoid —
//! per-face fold order-free (proven by `bloom_BU_converges`). This
//! bench measures fold throughput for the typical cell-CRDT workload:
//! inserting `(row:col, PropertyValue)` rows.

#![forbid(unsafe_code)]

use hashtrinity::Table;
use std::time::Instant;

/// Insert N rows into a Table. Reports elapsed nanos.
pub fn insert_rows(n: usize) -> (u128, Table<String, String>) {
    let mut t = Table::new();
    let start = Instant::now();
    for i in 0..n {
        t.insert(format!("r{}:c{}", i % 256, i / 256), format!("v-{i}"));
    }
    (start.elapsed().as_nanos(), t)
}

/// Fold sum: count of values that parse as numbers. Mirrors a typical
/// "sum a column" workload.
pub fn sum_numeric(t: &Table<String, String>) -> f64 {
    let mut sum = 0.0_f64;
    for (_, v) in t.iter() {
        if let Ok(n) = v.parse::<f64>() { sum += n; }
    }
    sum
}

/// Read N random keys from a Table of size N. Reports elapsed nanos.
pub fn random_reads(t: &Table<String, String>, reads: usize) -> u128 {
    let n = t.len();
    if n == 0 { return 0; }
    let start = Instant::now();
    let mut _hits = 0u64;
    for i in 0..reads {
        let r = i % n;
        let k = format!("r{}:c{}", r % 256, r / 256);
        if t.get(&k).is_some() { _hits += 1; }
    }
    start.elapsed().as_nanos()
}

/// Concatenate every value into a single String. Stresses the per-row
/// read path; mirrors a "print whole sheet" workload.
pub fn concat_dump(t: &Table<String, String>) -> String {
    let mut out = String::new();
    for (k, v) in t.iter() {
        out.push_str(k);
        out.push('=');
        out.push_str(v);
        out.push('\n');
    }
    out
}

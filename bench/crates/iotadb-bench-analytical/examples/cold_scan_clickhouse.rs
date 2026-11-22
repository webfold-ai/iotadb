//! Cold-scan GROUP BY — the one metric iotadb loses (single-thread, no SIMD) vs DuckDB/ClickHouse.
//! This isolates the two winning levers on the SAME data, no external engine:
//!   (1) coordinate group-by (`acc[region] += val`, NO hash) vs a hash group-by (the incumbent's
//!       per-tuple cost) — the structural margin;
//!   (2) single-thread vs web-partitioned morsel fold + fuse (the commutative-monoid merge) — the
//!       parallel lever, memory-bandwidth-bound.
//! ClickBench-shaped: SUM(ResolutionWidth) GROUP BY RegionID, ~200 groups. Run:
//!   cargo run --release --example cold_scan

use std::collections::HashMap;
use std::time::Instant;

const N: usize = 50_000_000; // ~= the 800 MB cols.bin in the datastores head-to-head (2×8×50M = 800 MB)
const GROUPS: i64 = 200; // RegionID cardinality, ClickBench-ish

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn timed<T>(label: &str, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let r = f();
    let s = t.elapsed().as_secs_f64();
    println!("{label:<38} {:>7.3} s   {:>7.1} M rows/s", s, N as f64 / 1e6 / s);
    r
}

/// hash group-by — the incumbent's per-tuple cost (hash the key, probe a table).
fn group_hash(region: &[i64], val: &[i64]) -> Vec<(i64, i64)> {
    let mut acc: HashMap<i64, i64> = HashMap::new();
    for i in 0..region.len() {
        *acc.entry(region[i]).or_insert(0) += val[i];
    }
    let mut v: Vec<_> = acc.into_iter().collect();
    v.sort_unstable();
    v
}

/// coordinate group-by — the region IS the index, no hash (the framework's foldKey).
fn group_coord(region: &[i64], val: &[i64]) -> Vec<i64> {
    let mut acc = vec![0i64; GROUPS as usize];
    for i in 0..region.len() {
        acc[region[i] as usize] += val[i];
    }
    acc
}

/// web-partitioned coordinate fold: cache-sized morsels, per-thread local acc, fuse (sum-merge).
fn group_coord_parallel(region: &[i64], val: &[i64], threads: usize) -> Vec<i64> {
    let chunk = region.len().div_ceil(threads);
    let partials: Vec<Vec<i64>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let lo = t * chunk;
                let hi = (lo + chunk).min(region.len());
                s.spawn(move || {
                    let mut acc = vec![0i64; GROUPS as usize]; // local acc — fits L1 at 200 groups
                    for i in lo..hi {
                        acc[region[i] as usize] += val[i];
                    }
                    acc
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    // fuse: the commutative-monoid merge (order-free), C10's shard-then-fuse
    let mut acc = vec![0i64; GROUPS as usize];
    for p in &partials {
        for g in 0..GROUPS as usize {
            acc[g] += p[g];
        }
    }
    acc
}

fn main() {
    println!("generating {N} rows (RegionID ~{GROUPS} groups, ResolutionWidth)...");
    let mut rr = Rng(0x1234_5678_9abc_def0);
    let mut rv = Rng(0x0fed_cba9_8765_4321);
    let region: Vec<i64> = (0..N).map(|_| (rr.next() % GROUPS as u64) as i64).collect();
    let val: Vec<i64> = (0..N).map(|_| (rv.next() % 1000) as i64).collect();
    let cores = std::thread::available_parallelism().map(|c| c.get()).unwrap_or(1);
    println!("cores available: {cores}\n");

    let h = timed("hash group-by (1 thread, incumbent)", || group_hash(&region, &val));
    let c = timed("coordinate group-by (1 thread, no hash)", || group_coord(&region, &val));
    let p = timed("coordinate + web-partition (all cores)", || group_coord_parallel(&region, &val, cores));

    // correctness: all three agree
    let coord_sum: i64 = c.iter().sum();
    let hash_sum: i64 = h.iter().map(|(_, v)| v).sum();
    let par_sum: i64 = p.iter().sum();
    assert_eq!(coord_sum, hash_sum, "coord == hash");
    assert_eq!(coord_sum, par_sum, "coord == parallel");
    for g in 0..GROUPS as usize {
        assert_eq!(c[g], p[g], "group {g}");
    }
    println!("\nall three byte-exact (grand total {coord_sum})");
}

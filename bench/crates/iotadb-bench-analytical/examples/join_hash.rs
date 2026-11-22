//! join — the hash-JOIN fight (ClickHouse's other core analytical op):
//!   SELECT count(*) FROM probe SEMI JOIN build ON probe.k = build.k
//! is: build a hash set/map on the (smaller) build side, then probe it with the (larger) probe stream,
//! counting matches. The JOIN decomposes into faces we already have and proved (CLICKHOUSE_FACES.md):
//!   build side  = REDUCE·by-key  → CoordMap (keystore-free), pipelined via count_each
//!   probe side  = STREAM         → get_each (the P-deep prefetch pipeline, optimal_depth_hides)
//! so the fight is a composition test: do the proven build + probe primitives beat hashbrown end to end?
//!
//!   cargo run --release -p hashtrinity --example join -- <backend> <build_n> <probe_n> [reps]
//!   backend ∈ { ours (CoordMap build + get_each probe), hb (hashbrown, FixedState) }
//!
//! This benchmark FOUND and got the probe non-termination bug FIXED: the old `descend` linear tail
//! walked a whole contiguous occupied block (dense keys land at `home(c)=c`) on a miss — O(n) per miss,
//! a spin at scale. The tail is now double hashing (scattered base + odd stride): guaranteed coverage
//! (terminates) and de-clustered. Result at build 5M ⋈ probe 20M (~50% miss): ours BUILD ~6.3 ns/key
//! (hb ~23, 3.6× — count_each pipeline + no keystore), PROBE ~23 ns/key (hb ~12 — our miss walk pays
//! what hb's SIMD tag skips). Net: hb wins this miss-heavy probe; the follow-ups are the SIMD tag on the
//! Regen probe (the miss filter) and the parallel two-level join.

use hashbrown::HashMap as HbMap;
use hashtrinity::FreqMap;
use std::hint::black_box;
use std::time::Instant;

fn splitmix64(s: &mut u64) -> u64 {
    *s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn vmhwm_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|n| n.parse().ok())
        })
        .unwrap_or(0)
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let backend = a.first().map(String::as_str).unwrap_or("ours").to_string();
    let build_n: usize = a.get(1).and_then(|s| s.parse().ok()).unwrap_or(10_000_000);
    let probe_n: usize = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(100_000_000);
    let reps: usize = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(3);

    // Build side: `build_n` distinct keys in [0, build_n). Probe side: `probe_n` keys drawn from
    // [0, 2*build_n) so ~50% match — the honest half-hit/half-miss join (both paths exercised).
    let build: Vec<u64> = (0..build_n as u64).collect();
    let mut s = 0x10_1A_u64;
    let probe: Vec<u64> = (0..probe_n)
        .map(|_| splitmix64(&mut s) % (2 * build_n as u64))
        .collect();
    let expected: i64 = probe.iter().filter(|&&k| (k as usize) < build_n).count() as i64;

    let governor = std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into());
    eprintln!("# join backend={backend} build={build_n} probe={probe_n} governor={governor}");

    let mut best_build = f64::INFINITY;
    let mut best_probe = f64::INFINITY;
    let mut matches = 0i64;
    for rep in 0..reps + 1 {
        let (bt, pt, m) = match backend.as_str() {
            "ours" => {
                let tb = Instant::now();
                // The NB face — the group-probe engine (16-wide tag glance miss filter, uniform
                // fold so no identity-home block). A join is exactly its use case (2^-64 fp).
                let mut m: FreqMap<u64, i64> = FreqMap::with_capacity(build_n);
                for &k in &build {
                    m.add(&k, 1);
                }
                let bd = tb.elapsed().as_secs_f64();
                let tp = Instant::now();
                let mut hits = 0i64;
                for &k in &probe {
                    if m.get(&k).is_some() {
                        hits += 1;
                    }
                }
                (bd, tp.elapsed().as_secs_f64(), hits)
            }
            "hb" => {
                use foldhash::fast::FixedState;
                let tb = Instant::now();
                let mut m: HbMap<u64, i64, FixedState> =
                    HbMap::with_capacity_and_hasher(build_n, FixedState::default());
                for &k in &build {
                    m.insert(k, 1);
                }
                let bd = tb.elapsed().as_secs_f64();
                let tp = Instant::now();
                let mut hits = 0i64;
                for &k in &probe {
                    if m.contains_key(&k) {
                        hits += 1;
                    }
                }
                (bd, tp.elapsed().as_secs_f64(), hits)
            }
            other => {
                eprintln!("unknown backend {other}");
                return;
            }
        };
        black_box(m);
        matches = m;
        if rep > 0 {
            best_build = best_build.min(bt * 1e9 / build_n as f64);
            best_probe = best_probe.min(pt * 1e9 / probe_n as f64);
        }
    }
    assert_eq!(matches, expected, "join match count must equal the ~50% that are < build_n");
    // R: backend build_ns/key probe_ns/key ; M: peak-RSS-KB matches
    println!("R {backend} join {build_n} {probe_n} build {best_build:.3} probe {best_probe:.3}");
    println!("M {backend} join {} {matches}", vmhwm_kb());
}

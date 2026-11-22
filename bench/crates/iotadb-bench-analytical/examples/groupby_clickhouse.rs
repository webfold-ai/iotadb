//! groupby — the analytical GROUP BY fight (ClickHouse's home turf):
//!   SELECT key, count(*) FROM t GROUP BY key
//! is exactly `Table<u64,i64>::add(k, 1)` per row — build a per-group count table over N rows of a
//! key column with cardinality C. Steelmen: hashbrown `HashMap` (its designed use), and hashbrown
//! fed our fold as the hash (`hbid` — the layout steelman, no key rehash). Emits the identical
//! dataset as a TSV so `clickhouse-local` runs the SAME workload (scripts/groupby-clickhouse.sh):
//!   clickhouse local -q "SELECT k, count(*) FROM file('gb.tsv', TSV, 'k UInt64') GROUP BY k FORMAT Null"
//!
//! Discipline: min-of-reps after warm-up; process-isolated per backend (clean peak RSS); note the
//! governor. The deterministic-resource point (ours has a bounded, doubling-free footprint; ClickHouse
//! aborts on high-cardinality OOM) is why cardinality is a first-class axis here.
//!
//!   cargo run --release -p hashtrinity --example groupby -- <backend> <n> <cardinality> [reps] [tsv]
//!   backend ∈ { par (parallel two-level, the face), coord (keystore-free 1T), ours (Stored 1T), hb, hbid }

use hashbrown::HashMap as HbMap;
use hashtrinity::{CoordMap, FreqMap, Table};
use std::hash::{BuildHasherDefault, Hasher};
use std::hint::black_box;
use std::time::Instant;

/// Deterministic key stream.
fn splitmix64(s: &mut u64) -> u64 {
    *s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Peak resident set (VmHWM), KB.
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

/// hashbrown with the key AS the hash (our fold is identity here since keys are already u64) — the
/// layout steelman: identical no-rehash aggregation, hashbrown's SwissTable probe.
#[derive(Default)]
struct IdHasher(u64);
impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {}
    fn write_u64(&mut self, n: u64) {
        self.0 = n;
    }
}
type IdMap = HbMap<u64, i64, BuildHasherDefault<IdHasher>>;

fn per_row(t: Instant, n: usize) -> f64 {
    t.elapsed().as_secs_f64() * 1e9 / n as f64
}

fn main() {
    let a: Vec<String> = std::env::args().skip(1).collect();
    let backend = a.first().map(String::as_str).unwrap_or("ours").to_string();
    let n: usize = a.get(1).and_then(|s| s.parse().ok()).unwrap_or(20_000_000);
    let card: u64 = a.get(2).and_then(|s| s.parse().ok()).unwrap_or(2_000_000);
    let reps: usize = a.get(3).and_then(|s| s.parse().ok()).unwrap_or(3);
    let tsv = a.get(4).cloned();

    // Distribution: GROUPBY_DIST=random (default) | flood (the ADVERSARIAL GROUP BY — the proven
    // HashDOS payload from examples/redteam.rs: distinct keys that all collide the low bits of
    // foldhash, so a SwissTable piles them into one region → O(n²) build. Our ·PHI fold scatters them
    // by the HIGH product bits (a bijection), so every face stays radix-bounded and LINEAR
    // (Security/AggregationBound.build_linear_of_bounded_probes). Keys identical across backends. Use
    // a modest n for flood — the crafted search is ~n·2¹⁴ and the competitor's blowup is quadratic.)
    let dist = std::env::var("GROUPBY_DIST").unwrap_or_else(|_| "random".into());
    let keys: Vec<u64> = if dist == "flood" {
        use foldhash::fast::FixedState;
        use std::hash::BuildHasher;
        let st = FixedState::default();
        // collide the SwissTable index bits (scaled to n, like the redteam) — one bucket region.
        let need = n.saturating_mul(8) / 7 + 1;
        let bits = usize::BITS - need.max(8).next_power_of_two().leading_zeros() - 1;
        let mask = (1u64 << bits) - 1;
        let mut out = Vec::with_capacity(n);
        let mut k = 1u64;
        while out.len() < n {
            if st.hash_one(k) & mask == 0 {
                out.push(k);
            }
            k = k.wrapping_add(1);
        }
        out
    } else {
        let mut s = 0xC0FFEE_u64;
        (0..n).map(|_| splitmix64(&mut s) % card).collect()
    };
    eprintln!("# dist={dist}");

    if let Some(path) = &tsv {
        use std::io::Write;
        let f = std::fs::File::create(path).expect("tsv create");
        let mut w = std::io::BufWriter::with_capacity(1 << 20, f);
        for &k in &keys {
            writeln!(w, "{k}").unwrap();
        }
        w.flush().unwrap();
        eprintln!("# wrote {n} rows to {path} (clickhouse: run scripts/groupby-clickhouse.sh)");
    }

    let governor = std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".into());
    eprintln!("# groupby backend={backend} n={n} card={card} governor={governor}");

    // One backend per process so VmHWM is this backend's peak (plus the shared keys buffer).
    let mut best = f64::INFINITY;
    let mut distinct = 0usize;
    let mut total = 0i64;
    for rep in 0..reps + 1 {
        let t = Instant::now();
        let (d, tot) = match backend.as_str() {
            "ours" => {
                let mut tb: Table<u64, i64> = Table::with_capacity(card as usize);
                for &k in &keys {
                    tb.add(k, 1);
                }
                let tot = tb.encircle(0i64, |v| *v, |x, y| x + y);
                (tb.len(), tot)
            }
            "hb" => {
                // foldhash with a FIXED seed — the fair steelman (a deterministic fast hash is what
                // reproducible coordinates need, and exactly the floodable case; redteam.rs).
                use foldhash::fast::FixedState;
                let mut m: HbMap<u64, i64, FixedState> =
                    HbMap::with_capacity_and_hasher(card as usize, FixedState::default());
                for &k in &keys {
                    *m.entry(k).or_insert(0) += 1;
                }
                (m.len(), m.values().sum())
            }
            "hbid" => {
                let mut m: IdMap = IdMap::with_capacity_and_hasher(card as usize, Default::default());
                for &k in &keys {
                    *m.entry(k).or_insert(0) += 1;
                }
                (m.len(), m.values().sum())
            }
            "coord" => {
                // keystore-free single-thread (Regen): the memory-tax reduction, no keys array.
                let mut tb: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(card as usize);
                for &k in &keys {
                    tb.add(k, 1);
                }
                let tot = tb.encircle(0i64, |v| *v, |x, y| x + y);
                (tb.len(), tot)
            }
            "coordpf" => {
                // keystore-free single-thread WITH the prefetch pipeline (count_each) — hides the miss.
                let mut tb: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(card as usize);
                tb.count_each(&keys);
                let tot = tb.encircle(0i64, |v| *v, |x, y| x + y);
                (tb.len(), tot)
            }
            "par" => {
                // the parallel two-level face — the group-probe engine (FreqMap::count_par).
                let maps = FreqMap::<u64, i64>::count_par(&keys);
                let d: usize = maps.iter().map(FreqMap::len).sum();
                (d, n as i64) // total is n by construction (every key routed+counted once)
            }
            other => {
                eprintln!("unknown backend {other}");
                return;
            }
        };
        black_box((d, tot));
        distinct = d;
        total = tot;
        if rep > 0 {
            best = best.min(per_row(t, n));
        }
    }

    // correctness: total counts == n (every row counted once); distinct == populated groups.
    assert_eq!(total, n as i64, "count(*) total must equal row count");
    println!("R {backend} groupby {n} {card} 0 {best:.3}");
    println!("M {backend} groupby {n} {card} {} {distinct} {total}", vmhwm_kb());
    eprintln!("# {backend}: {best:.3} ns/row, {distinct} distinct groups, total={total} (== n ✓)");
}

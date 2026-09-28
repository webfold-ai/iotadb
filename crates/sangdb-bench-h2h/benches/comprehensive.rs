//! Noise: criterion medians are trustworthy *within* one run; do NOT compare deltas across separate
//! runs — unchanged code swings ±20–40% from thermal/scheduling drift. For A/B, interleave in-process.
//!
//! The operation-level matrix — the bench that has to leave a serious engineer no doubt.
//!
//! We measure OPERATIONS ("build a table from N pairs", "read N keys", "iterate"), each library using
//! its best expression of that operation — not a hand-written `for map.get()` loop, which is the
//! anti-pattern this crate exists to delete (the recursor face IS that loop, internalized: `get_all`
//! / `FoldExt`). hashbrown has no bulk read, so its best "read N keys" is the loop; the substrate's is
//! `get_all`. That asymmetry is the point, not a thumb on the scale.
//!
//! Key kinds matter and are tested directly. `dense u64` = ids `0..n`, the coordinate path
//! (`home(c)=c`, no hash — the substrate's home turf). `String` = the opaque path, which must fold to
//! a coordinate (no structural edge per key).
//! Two scales: 10k (in-cache), 1M (out-of-cache). All maps hold `K -> i64`. Reproduce:
//!   cargo bench --bench comprehensive

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use hashbrown::HashMap as HbMap;
use hashtrinity::{CoordMap, FoldExt, Table};
use std::collections::HashMap as StdMap;
use std::hint::black_box;

const SIZES: [usize; 2] = [10_000, 1_000_000];

fn dense(n: usize) -> Vec<u64> {
    (0..n as u64).collect()
}
fn strs(n: usize) -> Vec<String> {
    (0..n)
        .map(|i| format!("key-{i:08}-{}", i.wrapping_mul(2654435761)))
        .collect()
}

// ── BUILD a K->i64 table from N distinct keys (each side's idiomatic build). ──────────────────────
fn build(c: &mut Criterion) {
    let mut g = c.benchmark_group("build");
    for &n in &SIZES {
        g.throughput(Throughput::Elements(n as u64));
        let dk = dense(n);
        g.bench_with_input(BenchmarkId::new("std/dense", n), &n, |b, _| {
            b.iter(|| {
                let mut m: StdMap<u64, i64> = StdMap::with_capacity(n);
                for &k in &dk {
                    *m.entry(k).or_insert(0) += 1;
                }
                black_box(m.len())
            })
        });
        g.bench_with_input(BenchmarkId::new("hashbrown/dense", n), &n, |b, _| {
            b.iter(|| {
                let mut m: HbMap<u64, i64> = HbMap::with_capacity(n);
                for &k in &dk {
                    *m.entry(k).or_insert(0) += 1;
                }
                black_box(m.len())
            })
        });
        g.bench_with_input(BenchmarkId::new("substrate/dense", n), &n, |b, _| {
            b.iter(|| black_box(dk.iter().copied().count_by(|k| k).len()))
        });
        // CoordMap: the coordinate-key build with NO identity vector (keys regenerate from the address).
        g.bench_with_input(BenchmarkId::new("coordmap/dense", n), &n, |b, _| {
            b.iter(|| {
                let mut m: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(n);
                for &k in &dk {
                    m.add(k, 1);
                }
                black_box(m.len())
            })
        });
        let sk = strs(n);
        let ks: Vec<&str> = sk.iter().map(|s| s.as_str()).collect();
        g.bench_with_input(BenchmarkId::new("hashbrown/String", n), &n, |b, _| {
            b.iter(|| {
                let mut m: HbMap<&str, i64> = HbMap::with_capacity(n);
                for k in &ks {
                    *m.entry(*k).or_insert(0) += 1;
                }
                black_box(m.len())
            })
        });
        g.bench_with_input(BenchmarkId::new("substrate/String", n), &n, |b, _| {
            b.iter(|| black_box(ks.iter().copied().count_by(|k| k).len()))
        });
    }
    g.finish();
}

// ── READ N keys, all present. hashbrown: the loop (its only way). substrate: get_all (native bulk),
//    plus a `substrate-loop` row = the anti-pattern, kept visible for skeptics. ────────────────────
fn read_hit(c: &mut Criterion) {
    let mut g = c.benchmark_group("read-hit");
    for &n in &SIZES {
        g.throughput(Throughput::Elements(n as u64));
        // dense u64 — the coordinate path
        let dk = dense(n);
        let mut hb: HbMap<u64, i64> = HbMap::with_capacity(n);
        let mut tm: Table<u64, i64> = Table::with_capacity(n);
        let mut cm: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(n);
        for &k in &dk {
            *hb.entry(k).or_insert(0) += 1;
            tm.add(k, 1);
            cm.add(k, 1);
        }
        g.bench_with_input(BenchmarkId::new("hashbrown-loop/dense", n), &n, |b, _| {
            b.iter(|| {
                black_box(
                    dk.iter()
                        .map(|k| hb.get(k).copied().unwrap_or(0))
                        .sum::<i64>(),
                )
            })
        });
        g.bench_with_input(
            BenchmarkId::new("substrate-get_all/dense", n),
            &n,
            |b, _| {
                b.iter(|| {
                    black_box(
                        tm.get_all(&dk)
                            .iter()
                            .filter_map(|v| v.copied())
                            .sum::<i64>(),
                    )
                })
            },
        );
        g.bench_with_input(BenchmarkId::new("substrate-loop/dense", n), &n, |b, _| {
            b.iter(|| {
                black_box(
                    dk.iter()
                        .map(|k| tm.get(k).copied().unwrap_or(0))
                        .sum::<i64>(),
                )
            })
        });
        // the coordinate face read: CoordMap (commensurate density) — load-independent, so ~the same.
        g.bench_with_input(BenchmarkId::new("coordmap-loop/dense", n), &n, |b, _| {
            b.iter(|| {
                black_box(
                    dk.iter()
                        .map(|k| cm.get(k).copied().unwrap_or(0))
                        .sum::<i64>(),
                )
            })
        });
        // String — the opaque path
        let sk = strs(n);
        let ks: Vec<&str> = sk.iter().map(|s| s.as_str()).collect();
        let mut hb2: HbMap<&str, i64> = HbMap::with_capacity(n);
        let mut tm2: Table<&str, i64> = Table::with_capacity(n);
        for k in &ks {
            *hb2.entry(*k).or_insert(0) += 1;
            tm2.add(*k, 1);
        }
        g.bench_with_input(BenchmarkId::new("hashbrown-loop/String", n), &n, |b, _| {
            b.iter(|| {
                black_box(
                    ks.iter()
                        .map(|k| hb2.get(*k).copied().unwrap_or(0))
                        .sum::<i64>(),
                )
            })
        });
        g.bench_with_input(
            BenchmarkId::new("substrate-get_all/String", n),
            &n,
            |b, _| {
                b.iter(|| {
                    black_box(
                        tm2.get_all(&ks)
                            .iter()
                            .filter_map(|v| v.copied())
                            .sum::<i64>(),
                    )
                })
            },
        );
        g.bench_with_input(
            BenchmarkId::new("substrate-get_each/String", n),
            &n,
            |b, _| {
                b.iter(|| {
                    let mut s = 0i64;
                    tm2.get_each(&ks, |_, v| s += v.copied().unwrap_or(0));
                    black_box(s)
                })
            },
        );
        g.bench_with_input(BenchmarkId::new("substrate-loop/String", n), &n, |b, _| {
            b.iter(|| {
                black_box(
                    ks.iter()
                        .map(|k| tm2.get(k).copied().unwrap_or(0))
                        .sum::<i64>(),
                )
            })
        });
    }
    g.finish();
}

// ── READ N absent keys (the empty-cone early-out). ───────────────────────────────────────────────
fn read_miss(c: &mut Criterion) {
    let mut g = c.benchmark_group("read-miss");
    for &n in &SIZES {
        g.throughput(Throughput::Elements(n as u64));
        let dk = dense(n);
        let miss: Vec<u64> = (n as u64..2 * n as u64).collect(); // disjoint, still dense range
        let mut hb: HbMap<u64, i64> = HbMap::with_capacity(n);
        let mut tm: Table<u64, i64> = Table::with_capacity(n);
        for &k in &dk {
            *hb.entry(k).or_insert(0) += 1;
            tm.add(k, 1);
        }
        g.bench_with_input(BenchmarkId::new("hashbrown-loop/dense", n), &n, |b, _| {
            b.iter(|| black_box(miss.iter().filter(|k| hb.get(*k).is_some()).count()))
        });
        g.bench_with_input(
            BenchmarkId::new("substrate-get_all/dense", n),
            &n,
            |b, _| b.iter(|| black_box(tm.get_all(&miss).iter().filter(|v| v.is_some()).count())),
        );
        let sk = strs(n);
        let ks: Vec<&str> = sk.iter().map(|s| s.as_str()).collect();
        let amiss: Vec<String> = (0..n).map(|i| format!("absent-{i}-xyz")).collect();
        let am: Vec<&str> = amiss.iter().map(|s| s.as_str()).collect();
        let mut hb2: HbMap<&str, i64> = HbMap::with_capacity(n);
        let mut tm2: Table<&str, i64> = Table::with_capacity(n);
        for k in &ks {
            *hb2.entry(*k).or_insert(0) += 1;
            tm2.add(*k, 1);
        }
        g.bench_with_input(BenchmarkId::new("hashbrown-loop/String", n), &n, |b, _| {
            b.iter(|| black_box(am.iter().filter(|k| hb2.get(*k).is_some()).count()))
        });
        g.bench_with_input(
            BenchmarkId::new("substrate-get_all/String", n),
            &n,
            |b, _| b.iter(|| black_box(tm2.get_all(&am).iter().filter(|v| v.is_some()).count())),
        );
    }
    g.finish();
}

// ── ITERATE: sum every value. ────────────────────────────────────────────────────────────────────
fn iterate(c: &mut Criterion) {
    let mut g = c.benchmark_group("iterate");
    for &n in &SIZES {
        g.throughput(Throughput::Elements(n as u64));
        let dk = dense(n);
        let mut hb: HbMap<u64, i64> = HbMap::with_capacity(n);
        let mut tm: Table<u64, i64> = Table::with_capacity(n);
        let mut cm: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(n);
        for &k in &dk {
            *hb.entry(k).or_insert(0) += 1;
            tm.add(k, 1);
            cm.add(k, 1);
        }
        g.bench_with_input(BenchmarkId::new("hashbrown/dense", n), &n, |b, _| {
            b.iter(|| black_box(hb.values().sum::<i64>()))
        });
        g.bench_with_input(BenchmarkId::new("substrate/dense", n), &n, |b, _| {
            b.iter(|| black_box(tm.iter().map(|(_, v)| *v).sum::<i64>()))
        });
        // the coordinate face: CoordMap at the commensurate density (load ~0.48, no dead slack).
        g.bench_with_input(BenchmarkId::new("coordmap/dense", n), &n, |b, _| {
            b.iter(|| black_box(cm.iter().map(|(_, v)| *v).sum::<i64>()))
        });
    }
    g.finish();
}

criterion_group!(benches, build, read_hit, read_miss, iterate);
criterion_main!(benches);

//! Noise: criterion medians hold *within* one run; do NOT compare across separate runs (±20–40% drift).
//!
//! Before/after: a hand-rolled `HashMap`/`HashSet` + `for` loop vs the equivalent hashtrinity
//! collector. Same data, same work. The point is to show the discipline costs nothing — the
//! face methods compile to the same `entry()` the loop would write by hand.

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use hashtrinity::FoldExt;
use std::collections::{HashMap, HashSet};
use std::hint::black_box;

const N: u64 = 200_000;

// Deterministic keys, ~1000 distinct (Knuth multiplicative hash mod 1000) — no rand dep.
fn keys() -> Vec<u64> {
    (0..N).map(|i| i.wrapping_mul(2654435761) % 1000).collect()
}

fn bench(c: &mut Criterion) {
    let d = keys();

    let mut g = c.benchmark_group("count");
    g.throughput(Throughput::Elements(N));
    g.bench_function("raw HashMap loop", |b| {
        b.iter(|| {
            let mut m: HashMap<u64, i64> = HashMap::new();
            for &k in &d {
                *m.entry(k).or_insert(0) += 1;
            }
            black_box(m)
        })
    });
    g.bench_function("hashtrinity count_by", |b| {
        b.iter(|| black_box(d.iter().copied().count_by(|k| k)))
    });
    g.finish();

    let mut g = c.benchmark_group("index (last write)");
    g.throughput(Throughput::Elements(N));
    g.bench_function("raw HashMap loop", |b| {
        b.iter(|| {
            let mut m: HashMap<u64, u64> = HashMap::new();
            for &k in &d {
                m.insert(k, k);
            }
            black_box(m)
        })
    });
    g.bench_function("hashtrinity index_by", |b| {
        b.iter(|| black_box(d.iter().copied().index_by(|k| (k, k))))
    });
    g.finish();

    let mut g = c.benchmark_group("group (adjacency)");
    g.throughput(Throughput::Elements(N));
    g.bench_function("raw HashMap loop", |b| {
        b.iter(|| {
            let mut m: HashMap<u64, Vec<u64>> = HashMap::new();
            for &k in &d {
                m.entry(k % 100).or_default().push(k);
            }
            black_box(m)
        })
    });
    g.bench_function("hashtrinity group_by", |b| {
        b.iter(|| black_box(d.iter().copied().group_by(|k| (k % 100, k))))
    });
    g.finish();

    let mut g = c.benchmark_group("set (membership)");
    g.throughput(Throughput::Elements(N));
    g.bench_function("raw HashSet loop", |b| {
        b.iter(|| {
            let mut s: HashSet<u64> = HashSet::new();
            for &k in &d {
                s.insert(k);
            }
            black_box(s)
        })
    });
    g.bench_function("hashtrinity set_by", |b| {
        b.iter(|| black_box(d.iter().copied().set_by(|k| k)))
    });
    g.finish();
}

criterion_group!(benches, bench);
criterion_main!(benches);

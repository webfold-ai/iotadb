//! Noise: criterion medians hold *within* one run; do NOT compare across separate runs (±20–40% drift).
//!
//! The encircle (surface-reduce) face vs the point-lookup container's only option: serial iterate.
//! hashbrown has no reduce primitive — to aggregate/detect over it you `.values().sum()` / `.iter()`,
//! serially. `encircle` reduces the whole surface in parallel (schedule-free, `preduceAt`). Two reads:
//! a sum (aggregate) and a min (the joint floor — the seam/resonance). Reproduce:
//!   cargo bench --bench encircle

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use hashbrown::HashMap as HbMap;
use hashtrinity::Table;
use std::hint::black_box;

fn bench(c: &mut Criterion) {
    for &n in &[1_000_000usize] {
        // dense coordinate keys; values = a scrambled i64 so min/sum are non-trivial.
        let keys: Vec<u64> = (0..n as u64).collect();
        let mut tm: Table<u64, i64> = Table::with_capacity(n);
        let mut hb: HbMap<u64, i64> = HbMap::with_capacity(n);
        for &k in &keys {
            let v = (k.wrapping_mul(2654435761) % 1_000_003) as i64;
            tm.add(k, v); // fresh key ⇒ value = v
            *hb.entry(k).or_insert(0) = v;
        }

        // ── sum: aggregate the whole surface ──
        let mut g = c.benchmark_group("encircle-sum");
        g.throughput(Throughput::Elements(n as u64));
        g.bench_with_input(BenchmarkId::new("hashbrown-iter", n), &n, |b, _| {
            b.iter(|| black_box(hb.values().sum::<i64>()))
        });
        g.bench_with_input(BenchmarkId::new("substrate-iter", n), &n, |b, _| {
            b.iter(|| black_box(tm.iter().map(|(_, v)| *v).sum::<i64>()))
        });
        g.bench_with_input(BenchmarkId::new("substrate-encircle", n), &n, |b, _| {
            b.iter(|| black_box(tm.encircle(0i64, |v| *v, |a, b| a + b)))
        });
        g.finish();

        // ── min: the joint floor (the seam / resonance point) ──
        let mut g = c.benchmark_group("encircle-min");
        g.throughput(Throughput::Elements(n as u64));
        g.bench_with_input(BenchmarkId::new("hashbrown-iter", n), &n, |b, _| {
            b.iter(|| black_box(hb.values().copied().min()))
        });
        g.bench_with_input(BenchmarkId::new("substrate-encircle", n), &n, |b, _| {
            b.iter(|| black_box(tm.encircle(i64::MAX, |v| *v, |a, b| a.min(b))))
        });
        g.finish();

        // ── seam: locate the entry at the floor (argmin) — the resonance point ──
        let mut g = c.benchmark_group("encircle-seam");
        g.throughput(Throughput::Elements(n as u64));
        g.bench_with_input(BenchmarkId::new("hashbrown-iter", n), &n, |b, _| {
            b.iter(|| black_box(hb.iter().min_by_key(|(_, v)| **v).map(|(k, _)| *k)))
        });
        g.bench_with_input(
            BenchmarkId::new("substrate-encircle_floor", n),
            &n,
            |b, _| b.iter(|| black_box(tm.encircle_floor(|v: &i64| *v).map(|(k, _)| *k))),
        );
        g.finish();
    }
}

criterion_group!(benches, bench);
criterion_main!(benches);

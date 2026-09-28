//! hashtrinity vs Cloudflare's `entropy-map` — a minimal-perfect-hash-function (MPHF) map, built
//! once and read-only after, optimized for extreme MEMORY compactness (2.10–2.71 bits/key claimed)
//! at large N (its own niche: e.g. CDN routing/IP-metadata tables). This is a different point on
//! the space/speed tradeoff than anything else benchmarked here — phf trades zero runtime build
//! cost for a small compile-time table; entropy-map trades an expensive runtime build (fingerprint
//! search over seeds) for a tiny persistent footprint. Tested on the shape it actually claims:
//! large N, build once, read many, report the memory footprint honestly for both sides.
//!
//! Reproduce: cargo bench --bench vs_entropymap

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use entropy_map::MapWithDict;
use hashtrinity::{CoordMap, Table};
use std::hint::black_box;

const SIZES: [usize; 2] = [10_000, 1_000_000];

fn dense(n: usize) -> Vec<u64> {
    (0..n as u64).collect()
}
fn strs(n: usize) -> Vec<String> {
    (0..n).map(|i| format!("key-{i:08}-{}", i.wrapping_mul(2654435761))).collect()
}

fn build(c: &mut Criterion) {
    let mut g = c.benchmark_group("build_vs_entropymap");
    for &n in &SIZES {
        g.throughput(Throughput::Elements(n as u64));
        let dk = dense(n);
        g.bench_with_input(BenchmarkId::new("entropymap/dense", n), &n, |b, _| {
            b.iter(|| {
                let m = MapWithDict::<u64, i64>::from_iter_with_params(
                    dk.iter().map(|&k| (k, k as i64)),
                    entropy_map::DEFAULT_GAMMA,
                )
                .unwrap();
                black_box(m)
            })
        });
        g.bench_with_input(BenchmarkId::new("coordmap/dense", n), &n, |b, _| {
            b.iter(|| {
                let mut t: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(n);
                for &k in &dk {
                    t.put(k, k as i64);
                }
                black_box(t)
            })
        });

        let sk = strs(n);
        g.bench_with_input(BenchmarkId::new("entropymap/string", n), &n, |b, _| {
            b.iter(|| {
                let m = MapWithDict::<String, i64>::from_iter_with_params(
                    sk.iter().enumerate().map(|(i, k)| (k.clone(), i as i64)),
                    entropy_map::DEFAULT_GAMMA,
                )
                .unwrap();
                black_box(m)
            })
        });
        g.bench_with_input(BenchmarkId::new("table/string", n), &n, |b, _| {
            b.iter(|| {
                let mut t: Table<&str, i64> = Table::with_capacity(n);
                for (i, k) in sk.iter().enumerate() {
                    t.put(k.as_str(), i as i64);
                }
                black_box(t)
            })
        });
    }
    g.finish();
}

fn get(c: &mut Criterion) {
    let mut g = c.benchmark_group("get_vs_entropymap");
    for &n in &SIZES {
        g.throughput(Throughput::Elements(n as u64));
        let dk = dense(n);
        let em = MapWithDict::<u64, i64>::from_iter_with_params(
            dk.iter().map(|&k| (k, k as i64)),
            entropy_map::DEFAULT_GAMMA,
        )
        .unwrap();
        let mut coord: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(n);
        for &k in &dk {
            coord.put(k, k as i64);
        }
        g.bench_with_input(BenchmarkId::new("entropymap/dense", n), &n, |b, _| {
            b.iter(|| {
                let mut s = 0i64;
                for &k in &dk {
                    s += em.get(&k).copied().unwrap_or(0);
                }
                black_box(s)
            })
        });
        g.bench_with_input(BenchmarkId::new("coordmap/dense", n), &n, |b, _| {
            b.iter(|| {
                let mut s = 0i64;
                for &k in &dk {
                    s += coord.get(&k).copied().unwrap_or(0);
                }
                black_box(s)
            })
        });
    }
    g.finish();
}

// Not a criterion timing bench — a one-shot, printed memory-footprint comparison at 1M keys.
// entropy-map's whole selling point is bits/key, so the honest report has to include it.
fn footprint(_c: &mut Criterion) {
    let n = 1_000_000usize;
    let dk = dense(n);

    let em = MapWithDict::<u64, i64>::from_iter_with_params(
        dk.iter().map(|&k| (k, k as i64)),
        entropy_map::DEFAULT_GAMMA,
    )
    .unwrap();
    let mut coord: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(n);
    for &k in &dk {
        coord.put(k, k as i64);
    }

    let em_bytes = em.size();
    let coord_bytes = coord.capacity() * (std::mem::size_of::<u64>() + std::mem::size_of::<i64>());
    println!(
        "\nfootprint @ 1M dense u64->i64: entropy-map {} bytes ({:.2} bits/key) vs CoordMap {} bytes ({:.2} bits/key) — ratio {:.1}x",
        em_bytes,
        (em_bytes as f64 * 8.0) / n as f64,
        coord_bytes,
        (coord_bytes as f64 * 8.0) / n as f64,
        coord_bytes as f64 / em_bytes as f64,
    );
}

criterion_group!(benches, build, get, footprint);
criterion_main!(benches);

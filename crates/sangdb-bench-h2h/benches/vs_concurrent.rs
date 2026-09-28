//! hashtrinity vs the concurrent-shared-map field: DashMap (sharded RwLock), Flurry (lock-free,
//! a Java ConcurrentHashMap port), Papaya (lock-free, read-optimized), Flashmap (left-right,
//! single-writer/many-reader). `Table`/`CoordMap` have NO interior mutability at all — no Arc,
//! RwLock, Mutex, or shard anywhere in the source — so this is a genuinely different animal from
//! the owned-map comparisons in comprehensive.rs/vs_alternatives.rs. Two honest workloads, each
//! matched to what the competitor actually claims, not forced into one shape:
//!
//! (A) PARALLEL COUNTING BUILD — T threads turn M events into a K->i64 histogram. This is the
//! shape `Table::fuse` is proven for (`fusion_is_commutative_monoid`, the accumulator/count face,
//! `HashTrinity.lean`): each thread builds its OWN local `CoordMap` with zero shared memory, then
//! the T locals fuse in one commutative merge. Compare against DashMap/Papaya/Flurry doing the
//! SAME histogram via their native atomic upsert on ONE shared live instance — the concurrent-map
//! field's actual selling point. Flashmap is excluded here: it is single-writer by design, not
//! built for T-writer contention, and forcing that shape on it would misrepresent it the same way
//! benchmarking phf on a million dynamic keys would misrepresent phf.
//!
//! (B) READ-HEAVY SHARED ACCESS — populate once, then T reader threads sweep `get` concurrently.
//! This IS flashmap's niche (one writer publishes, many readers never block) so it's included
//! here. `Table` has no concurrent-safe live-sharing story at all, so the honest baseline is the
//! naive one: `RwLock<CoordMap>`, T threads each taking a read lock per sweep. Reported plainly,
//! not dressed up either way — this is the workload hashtrinity was NOT designed for.
//!
//! Reproduce: cargo bench --bench vs_concurrent

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use dashmap::DashMap;
use flurry::HashMap as FlurryMap;
use hashtrinity::CoordMap;
use papaya::HashMap as PapayaMap;
use std::hint::black_box;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::RwLock;

const THREADS: usize = 8;
const N_KEYS: u64 = 100_000;
const EVENTS: usize = 2_000_000;

fn events() -> Vec<u64> {
    (0..EVENTS as u64).map(|i| i.wrapping_mul(2654435761) % N_KEYS).collect()
}

// ── A. Parallel counting build ──────────────────────────────────────────────────────────────
fn counting_build(c: &mut Criterion) {
    let ev = events();
    let chunk_len = ev.len() / THREADS;
    let chunks: Vec<&[u64]> = ev.chunks(chunk_len).collect();

    let mut g = c.benchmark_group("concurrent_counting_build");
    g.throughput(Throughput::Elements(EVENTS as u64));

    g.bench_function("hashtrinity/shard_then_fuse", |b| {
        b.iter(|| {
            let locals: Vec<CoordMap<u64, i64>> = std::thread::scope(|scope| {
                let handles: Vec<_> = chunks
                    .iter()
                    .map(|chunk| {
                        scope.spawn(move || {
                            let mut t: CoordMap<u64, i64> =
                                CoordMap::coordinate_with_capacity(N_KEYS as usize);
                            for &k in *chunk {
                                t.add(k, 1);
                            }
                            t
                        })
                    })
                    .collect();
                handles.into_iter().map(|h| h.join().unwrap()).collect()
            });
            let mut merged = locals.into_iter();
            let mut acc = merged.next().unwrap();
            for t in merged {
                acc.fuse(t, |a, b| a + b);
            }
            black_box(acc)
        })
    });

    g.bench_function("dashmap/native_entry", |b| {
        b.iter(|| {
            let map: DashMap<u64, i64> = DashMap::with_capacity(N_KEYS as usize);
            std::thread::scope(|scope| {
                for chunk in &chunks {
                    let map = &map;
                    scope.spawn(move || {
                        for &k in *chunk {
                            *map.entry(k).or_insert(0) += 1;
                        }
                    });
                }
            });
            black_box(map)
        })
    });

    g.bench_function("papaya/update_or_insert_with", |b| {
        b.iter(|| {
            let map: PapayaMap<u64, i64> = PapayaMap::with_capacity(N_KEYS as usize);
            std::thread::scope(|scope| {
                for chunk in &chunks {
                    let map = &map;
                    scope.spawn(move || {
                        let guard = map.guard();
                        for &k in *chunk {
                            map.update_or_insert_with(k, |v| v + 1, || 1, &guard);
                        }
                    });
                }
            });
            black_box(map)
        })
    });

    g.bench_function("flurry/atomic_counter", |b| {
        b.iter(|| {
            let map: FlurryMap<u64, AtomicI64> = FlurryMap::with_capacity(N_KEYS as usize);
            std::thread::scope(|scope| {
                for chunk in &chunks {
                    let map = &map;
                    scope.spawn(move || {
                        let guard = map.guard();
                        for &k in *chunk {
                            let counter = match map.try_insert(k, AtomicI64::new(0), &guard) {
                                Ok(v) => v,
                                Err(e) => e.current,
                            };
                            counter.fetch_add(1, Ordering::Relaxed);
                        }
                    });
                }
            });
            black_box(map)
        })
    });

    g.finish();
}

// ── B. Read-heavy shared access ─────────────────────────────────────────────────────────────
fn read_heavy(c: &mut Criterion) {
    let dk: Vec<u64> = (0..N_KEYS).collect();

    let mut g = c.benchmark_group("concurrent_read_heavy");
    g.throughput(Throughput::Elements(N_KEYS * THREADS as u64));

    // hashtrinity's own idiom: ONE call, internally sharded across cores — not T manually
    // spawned OS threads. Included for context, not as a like-for-like row.
    let mut coord: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(N_KEYS as usize);
    for &k in &dk {
        coord.put(k, k as i64);
    }
    g.bench_function("hashtrinity/get_all_single_call", |b| {
        b.iter(|| {
            let out = coord.get_all(&dk);
            black_box(out.iter().filter_map(|v| v.copied()).sum::<i64>())
        })
    });

    // The naive baseline for "many independent OS threads sharing ONE live map": lock it.
    let locked: RwLock<CoordMap<u64, i64>> = RwLock::new({
        let mut t: CoordMap<u64, i64> = CoordMap::coordinate_with_capacity(N_KEYS as usize);
        for &k in &dk {
            t.put(k, k as i64);
        }
        t
    });
    g.bench_function("hashtrinity/rwlock_t_readers", |b| {
        b.iter(|| {
            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    let locked = &locked;
                    let dk = &dk;
                    scope.spawn(move || {
                        let guard = locked.read().unwrap();
                        let mut s = 0i64;
                        for &k in dk.iter() {
                            s += guard.get(&k).copied().unwrap_or(0);
                        }
                        black_box(s)
                    });
                }
            });
        })
    });

    let dmap: DashMap<u64, i64> = DashMap::with_capacity(N_KEYS as usize);
    for &k in &dk {
        dmap.insert(k, k as i64);
    }
    g.bench_function("dashmap/t_readers", |b| {
        b.iter(|| {
            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    let dmap = &dmap;
                    let dk = &dk;
                    scope.spawn(move || {
                        let mut s = 0i64;
                        for &k in dk.iter() {
                            s += dmap.get(&k).map(|v| *v).unwrap_or(0);
                        }
                        black_box(s)
                    });
                }
            });
        })
    });

    let pmap: PapayaMap<u64, i64> = PapayaMap::with_capacity(N_KEYS as usize);
    {
        let guard = pmap.guard();
        for &k in &dk {
            pmap.insert(k, k as i64, &guard);
        }
    }
    g.bench_function("papaya/t_readers", |b| {
        b.iter(|| {
            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    let pmap = &pmap;
                    let dk = &dk;
                    scope.spawn(move || {
                        let guard = pmap.guard();
                        let mut s = 0i64;
                        for &k in dk.iter() {
                            s += pmap.get(&k, &guard).copied().unwrap_or(0);
                        }
                        black_box(s)
                    });
                }
            });
        })
    });

    let fmap: FlurryMap<u64, i64> = FlurryMap::with_capacity(N_KEYS as usize);
    {
        let guard = fmap.guard();
        for &k in &dk {
            fmap.insert(k, k as i64, &guard);
        }
    }
    g.bench_function("flurry/t_readers", |b| {
        b.iter(|| {
            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    let fmap = &fmap;
                    let dk = &dk;
                    scope.spawn(move || {
                        let guard = fmap.guard();
                        let mut s = 0i64;
                        for &k in dk.iter() {
                            s += fmap.get(&k, &guard).copied().unwrap_or(0);
                        }
                        black_box(s)
                    });
                }
            });
        })
    });

    let (mut fw, fr) = flashmap::new::<u64, i64>();
    {
        let mut guard = fw.guard();
        for &k in &dk {
            guard.insert(k, k as i64);
        }
        guard.publish();
    }
    g.bench_function("flashmap/t_readers", |b| {
        b.iter(|| {
            std::thread::scope(|scope| {
                for _ in 0..THREADS {
                    let fr = fr.clone();
                    let dk = &dk;
                    scope.spawn(move || {
                        let guard = fr.guard();
                        let mut s = 0i64;
                        for &k in dk.iter() {
                            s += guard.get(&k).copied().unwrap_or(0);
                        }
                        black_box(s)
                    });
                }
            });
        })
    });

    g.finish();
}

criterion_group!(benches, counting_build, read_heavy);
criterion_main!(benches);

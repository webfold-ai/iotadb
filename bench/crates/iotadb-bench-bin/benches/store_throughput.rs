//! bench/store_throughput — Criterion benches for the hashtrinity Table
//! (the K::Coord fold carrier; underpins `iotadb::Store = Table<String,
//! String>`). Three workloads: bulk insert, fold-sum, random read.

use criterion::{criterion_group, criterion_main, Criterion};
use iotadb_bench_store::{concat_dump, insert_rows, random_reads, sum_numeric};

fn bench_insert(c: &mut Criterion) {
    let mut g = c.benchmark_group("store_insert");
    for n in [1_000, 10_000, 100_000] {
        g.bench_function(&format!("n={n}"), |b| {
            b.iter(|| {
                let (_ns, _t) = insert_rows(n);
            })
        });
    }
    g.finish();
}

fn bench_fold_sum(c: &mut Criterion) {
    let mut g = c.benchmark_group("store_fold_sum");
    for n in [1_000, 10_000, 100_000] {
        let (_ns, t) = insert_rows(n);
        g.bench_function(&format!("n={n}"), |b| b.iter(|| sum_numeric(&t)));
    }
    g.finish();
}

fn bench_random_reads(c: &mut Criterion) {
    let mut g = c.benchmark_group("store_random_reads");
    for n in [1_000, 10_000, 100_000] {
        let (_ns, t) = insert_rows(n);
        g.bench_function(&format!("n={n}"), |b| {
            b.iter(|| random_reads(&t, n))
        });
    }
    g.finish();
}

fn bench_concat_dump(c: &mut Criterion) {
    let mut g = c.benchmark_group("store_concat_dump");
    for n in [1_000, 10_000] {
        let (_ns, t) = insert_rows(n);
        g.bench_function(&format!("n={n}"), |b| {
            b.iter(|| concat_dump(&t).len())
        });
    }
    g.finish();
}

criterion_group! {
    name = store;
    config = Criterion::default().sample_size(20);
    targets = bench_insert, bench_fold_sum, bench_random_reads, bench_concat_dump
}
criterion_main!(store);

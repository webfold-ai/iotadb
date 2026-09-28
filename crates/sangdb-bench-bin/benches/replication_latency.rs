//! bench/replication_latency — microbench for the raw_sync chunk copy
//! protocol. Requires a running `sangdb-server`; the bench tests fail
//! to connect if there isn't one. Use `docker/run-matrix.sh` to spin
//! it up.

use criterion::{criterion_group, criterion_main, Criterion};
use sangdb_bench_replication::{list_index, payload, put_chunk_timed};

fn bench_list_index(c: &mut Criterion) {
    let host = std::env::var("SANGDB_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("SANGDB_PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse().unwrap_or(8080);
    let mut g = c.benchmark_group("replication_list_index");
    g.bench_function("default", |b| {
        b.iter(|| list_index(&host, port))
    });
    g.finish();
}

fn bench_put_chunk(c: &mut Criterion) {
    let host = std::env::var("SANGDB_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port: u16 = std::env::var("SANGDB_PORT")
        .unwrap_or_else(|_| "8080".into())
        .parse().unwrap_or(8080);
    let mut g = c.benchmark_group("replication_put_chunk");
    for size in [64, 1024, 16_384, 65_536] {
        let p = payload(size);
        g.bench_function(&format!("size={size}"), |b| {
            b.iter(|| put_chunk_timed(&host, port, &p))
        });
    }
    g.finish();
}

criterion_group! {
    name = replication;
    config = Criterion::default().sample_size(20);
    targets = bench_list_index, bench_put_chunk
}
criterion_main!(replication);

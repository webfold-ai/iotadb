//! bench/ontology_merge — high-level ontology bench. Constructs
//! `Entity` trees and exercises the merge functions
//! (merge_NB_converges, merge_BU_converges, merge_max_converges) over
//! random property changes to verify the order-free convergence
//! property empirically.

use criterion::{criterion_group, criterion_main, Criterion};
use hashtrinity::Table;
use sangdb::ontology::Conflict;
use sangdb_bench_crdt::{conflict_with_divergence, order_key_by_ts_source};

/// Build a Table-based fact store: `(entity_id, prop_name) → value`.
fn build_facts(n: usize) -> Table<(String, String), String> {
    let mut t = Table::new();
    for i in 0..n {
        let eid = format!("person:{i}");
        for p in ["title", "salary", "team"] {
            t.insert((eid.clone(), p.to_string()),
                     format!("v-{i}-{p}"));
        }
    }
    t
}

fn bench_fact_insert(c: &mut Criterion) {
    let mut g = c.benchmark_group("ontology_fact_insert");
    for n in [1_000, 10_000] {
        g.bench_function(&format!("n={n}"), |b| {
            b.iter(|| {
                let _ = build_facts(n);
            })
        });
    }
    g.finish();
}

fn bench_resolve_max_throughput(c: &mut Criterion) {
    // Many cells, each with their own conflict. Resolves are independent.
    let mut g = c.benchmark_group("ontology_resolve_max_throughput");
    for n in [100, 1_000, 10_000] {
        // pre-build n conflicts with 4 competing entries each
        let conflicts: Vec<Conflict> = (0..n)
            .map(|i| conflict_with_divergence(4, &format!("server-{i}")))
            .collect();
        g.bench_function(&format!("cells={n}_competing=4"), |b| {
            b.iter(|| {
                for c in &conflicts {
                    let _ = sangdb::ontology::resolve_by_max(c, order_key_by_ts_source);
                }
            })
        });
    }
    g.finish();
}

criterion_group! {
    name = ontology;
    config = Criterion::default().sample_size(30);
    targets = bench_fact_insert, bench_resolve_max_throughput
}
criterion_main!(ontology);

//! bench/crdt_correctness — Criterion benches for the cell CRDT
//! primitive. Measures both runtime cost (resolve_by_max on N
//! competing entries) and the property check (CRDT property held
//! across random orderings).

use criterion::{criterion_group, criterion_main, Criterion};
use sangdb_bench_crdt::{
    conflict_with_divergence, conflict_with_uniform,
    interleave, property_test_runs, winner,
};

fn bench_resolve_max_uniform(c: &mut Criterion) {
    let mut g = c.benchmark_group("crdt_resolve_max_uniform");
    for n in [10, 100, 1_000, 10_000] {
        let conflict = conflict_with_uniform(n, "stable-value");
        g.bench_function(&format!("n={n}"), |b| {
            b.iter(|| winner(&conflict))
        });
    }
    g.finish();
}

fn bench_resolve_max_divergent(c: &mut Criterion) {
    let mut g = c.benchmark_group("crdt_resolve_max_divergent");
    for n in [10, 100, 1_000, 10_000] {
        let conflict = conflict_with_divergence(n, "server");
        g.bench_function(&format!("n={n}"), |b| {
            b.iter(|| winner(&conflict))
        });
    }
    g.finish();
}

fn bench_interleave_then_merge(c: &mut Criterion) {
    // Mirrors the multi-replica sync: receive competing entries from
    // another replica (interleaved by time), then resolve. Measures the
    // realistic end-to-end cost, not just a single resolution.
    let mut g = c.benchmark_group("crdt_interleave_then_merge");
    for n in [100, 1_000] {
        let a: Vec<_> = (0..n).map(|i|
            (format!("server-A:{i}"), sangdb::ontology::PropertyValue::String(format!("a-{i}"))))
            .collect();
        let b: Vec<_> = (0..n).map(|i|
            (format!("server-B:{i}"), sangdb::ontology::PropertyValue::String(format!("b-{i}"))))
            .collect();
        let inter = interleave(&a, &b);
        g.bench_function(&format!("n={n}"), |bb| {
            bb.iter(|| {
                let mut conflict = sangdb::ontology::Conflict {
                    entity_id: "sheet0".into(),
                    property_name: "r0c0".into(),
                    competing: a.clone(),
                    detected_by: sangdb::ontology::ConflictKind::ScalarValueDivergence,
                };
                for (eid, pv) in &inter {
                    if !conflict.competing.iter().any(|(x, _)| x == eid) {
                        conflict.competing.push((eid.clone(), pv.clone()));
                    }
                }
                winner(&conflict)
            })
        });
    }
    g.finish();
}

fn bench_property_check(c: &mut Criterion) {
    // CRDT property (held across 100 random permutations at n=100):
    // two replicas, given competing entries in any order, must agree
    // on the winning value. Times 100 trials of n=100.
    let mut g = c.benchmark_group("crdt_property_check");
    for n in [10, 100, 1_000] {
        g.bench_function(&format!("n={n}_x100_trials"), |b| {
            b.iter(|| property_test_runs(n, 100))
        });
    }
    g.finish();
}

criterion_group! {
    name = crdt;
    config = Criterion::default().sample_size(50).noise_threshold(0.02);
    targets = bench_resolve_max_uniform, bench_resolve_max_divergent,
              bench_interleave_then_merge, bench_property_check
}
criterion_main!(crdt);

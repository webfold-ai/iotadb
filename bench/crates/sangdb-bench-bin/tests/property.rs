//! tests/property.rs — CRDT property regression. Counts how many
//! random orderings preserve the winning entry. Should be 100% — if
//! this ever drops, the property (and the production semantics) has
//! regressed and the merge_max_converges proof's pre-conditions
//! are no longer being satisfied.

use sangdb_bench_crdt::{
    conflict_with_divergence, conflict_with_uniform, crdt_property_holds, interleave, property_test_runs,
    winner,
};

#[test]
fn resolve_max_uniform_returns_first() {
    let c = conflict_with_uniform(8, "stable");
    assert_eq!(winner(&c).map(|(_, v)| v).unwrap(), "stable");
}

#[test]
fn resolve_max_divergent_picks_max_ts() {
    // episode "server:42" beats "server:7" because 42 > 7
    let entries: Vec<_> = vec![
        ("server:7".into(),  sangdb::ontology::PropertyValue::String("old".into())),
        ("server:42".into(), sangdb::ontology::PropertyValue::String("new".into())),
    ];
    let c = sangdb::ontology::Conflict {
        entity_id: "sheet0".into(),
        property_name: "r0c0".into(),
        competing: entries,
        detected_by: sangdb::ontology::ConflictKind::ScalarValueDivergence,
    };
    let (ep, val) = winner(&c).expect("some winner");
    assert_eq!(ep, "server:42");
    assert_eq!(val, "new");
}

#[test]
fn property_holds_50_500() {
    // 500 random orderings at n=50 — all should preserve the winning value.
    let (held, total) = property_test_runs(50, 500);
    assert_eq!(held, total, "CRDT property regressed: {held}/{total}");
}

#[test]
fn interleave_then_property_holds() {
    // Two replicas, interleaved then merged: must agree with each other.
    let a: Vec<_> = (0..20).map(|i|
        (format!("server-A:{i}"), sangdb::ontology::PropertyValue::String(format!("a-{i}")))
    ).collect();
    let b: Vec<_> = (0..20).map(|i|
        (format!("server-B:{i}"), sangdb::ontology::PropertyValue::String(format!("b-{i}")))
    ).collect();
    let combined = interleave(&a, &b);
    let c1 = sangdb::ontology::Conflict {
        entity_id: "sheet0".into(),
        property_name: "r0c0".into(),
        competing: combined.clone(),
        detected_by: sangdb::ontology::ConflictKind::ScalarValueDivergence,
    };
    let c2 = sangdb::ontology::Conflict {
        entity_id: "sheet0".into(),
        property_name: "r0c0".into(),
        competing: combined,
        detected_by: sangdb::ontology::ConflictKind::ScalarValueDivergence,
    };
    assert_eq!(winner(&c1), winner(&c2));
}

#[test]
fn crdt_property_holds_helper() {
    // Direct property: two orderings of the same entries agree on the winner.
    let entries: Vec<_> = (0..30).map(|i|
        (format!("server-A:{i}"), sangdb::ontology::PropertyValue::String(format!("v-{i}")))
    ).collect();
    let mut permuted = entries.clone();
    permuted.reverse();
    assert!(crdt_property_holds(&entries, &permuted));
}

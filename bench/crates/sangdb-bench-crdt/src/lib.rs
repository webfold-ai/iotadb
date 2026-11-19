//! `sangdb-bench-crdt` — direct microbenchmark of the cell-CRDT
//! primitive. Bypasses the HTTP layer so the numbers reflect the
//! Rust impl, not the wire. Compared against the ontology-RDF baseline
//! for the same property on the same data shape.
//!
//! Theorem under test: `sangdb::ontology::conflicts::resolve_by_max<T: Ord>`
//! is CRDT-correct — over any `LinearOrder`, the winner is unique and
//! order-free (proven as `merge_max_converges` in
//! `sanguine/proof/Closures/Applied/OntologyClosure.lean`). Property test:
//! two replicas given any permutation of competing entries must arrive
//! at the same winning value.

#![forbid(unsafe_code)]

use sangdb::ontology::{
    resolve_by_max, Conflict, ConflictKind, PropertyValue,
};
use std::collections::HashSet;

/// One competing entry — `(episode_id, PropertyValue::String)`.
pub type Entry = (String, PropertyValue);

/// Construct a Conflict over `n` competing writes, all with the same
/// `value` so the merge returns the FIRST inserted (no real CRDT
/// exercise). Used in the no-conflict baseline bench.
pub fn conflict_with_uniform(n: usize, value: &str) -> Conflict {
    let competing: Vec<Entry> = (0..n).map(|i|
        (format!("episode-{i}"), PropertyValue::String(value.into()))
    ).collect();
    Conflict {
        entity_id: "sheet0".into(),
        property_name: "r0c0".into(),
        competing,
        detected_by: ConflictKind::ScalarValueDivergence,
    }
}

/// Construct a Conflict with `n` competing entries that are all
/// different. Used for the conflict-resolution bench — the merge has
/// to do real work picking the max.
pub fn conflict_with_divergence(n: usize, prefix: &str) -> Conflict {
    let competing: Vec<Entry> = (0..n).map(|i| {
        (format!("{prefix}-{i}"), PropertyValue::String(format!("val-{i}")))
    }).collect();
    Conflict {
        entity_id: "sheet0".into(),
        property_name: "r0c0".into(),
        competing,
        detected_by: ConflictKind::ScalarValueDivergence,
    }
}

/// Order key: max by (ts, source). Stable across replicas because
/// source ID is itself a total order — the proof of `merge_max_converges`
/// is over any `LinearOrder`, and lexicographic `<String>` is one.
pub fn order_key_by_ts_source(episode: &str, _pv: &PropertyValue) -> (u64, String) {
    if let Some(colon) = episode.find(':') {
        let src = &episode[..colon];
        let ts_str = &episode[colon + 1..];
        let ts: u64 = ts_str.parse().unwrap_or(0);
        (ts, src.to_string())
    } else {
        (0, episode.to_string())
    }
}

/// Apply resolve_by_max and return the winner as `(episode_id, value_str)`.
/// None if competing is empty (shouldn't happen with our builders).
pub fn winner(c: &Conflict) -> Option<(String, String)> {
    resolve_by_max(c, order_key_by_ts_source).map(|(e, v)| {
        let s = match v {
            PropertyValue::String(s) => s.clone(),
            PropertyValue::Number(n) => n.to_string(),
            PropertyValue::Boolean(b) => b.to_string(),
            _ => "<other>".into(),
        };
        (e.to_string(), s)
    })
}

/// Property test: given competing entries inserted in two orders,
/// `winner` is the same. This is the CRDT property the Lean proof
/// established; the Rust implementation must preserve it.
pub fn crdt_property_holds(entries_a: &[Entry], entries_b: &[Entry]) -> bool {
    let mut c_a = Conflict {
        entity_id: "sheet0".into(),
        property_name: "r0c0".into(),
        competing: entries_a.to_vec(),
        detected_by: ConflictKind::ScalarValueDivergence,
    };
    let mut c_b = Conflict {
        entity_id: "sheet0".into(),
        property_name: "r0c0".into(),
        competing: entries_b.to_vec(),
        detected_by: ConflictKind::ScalarValueDivergence,
    };
    // Strip PropertyValue strings to compare cleanly.
    let pv_str = |pv: &PropertyValue| match pv {
        PropertyValue::String(s) => s.clone(),
        _ => format!("{pv:?}"),
    };
    // shuffle b and merge into a - this is exactly what a sync would do
    let mut rng_state: u64 = 0xDEAD_BEEF_CAFE_BABE;
    let mut b_vec = entries_b.to_vec();
    // Fisher-Yates with a simple LCG
    for i in (1..b_vec.len()).rev() {
        rng_state = rng_state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let j = (rng_state as usize) % (i + 1);
        b_vec.swap(i, j);
    }
    for e in b_vec {
        if !c_a.competing.iter().any(|(eid, _)| eid == &e.0) {
            c_a.competing.push(e);
        }
    }
    let wa = winner(&c_a);
    let wb = winner(&c_b);
    match (wa, wb) {
        (Some((ea, va)), Some((eb, vb))) => ea == eb && pv_str_unwrap(&va) == pv_str_unwrap(&vb),
        (None, None) => true,
        _ => false,
    }
}

fn pv_str_unwrap(s: &str) -> String { s.to_string() }

/// Run a property test over many random permutations and return the
/// number of times the CRDT property held vs total attempts.
pub fn property_test_runs(n: usize, runs: usize) -> (usize, usize) {
    // Build base entries
    let base: Vec<Entry> = (0..n).map(|i| {
        (format!("server-A:{i}"), PropertyValue::String(format!("v-{i}")))
    }).collect();
    let mut held = 0;
    for r in 0..runs {
        // Permute by a deterministic shuffle seeded with r
        let mut permuted = base.clone();
        let mut s: u64 = (r as u64).wrapping_mul(0x9E3779B97F4A7C15);
        for i in (1..permuted.len()).rev() {
            s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let j = (s as usize) % (i + 1);
            permuted.swap(i, j);
        }
        if crdt_property_holds(&base, &permuted) {
            held += 1;
        }
    }
    (held, runs)
}

/// Build a complementary set of competing entries from a "second
/// replica" — useful in scenarios where the second replica has writes
/// (server-B) interleaved with the first replica's (server-A).
pub fn interleave(a: &[Entry], b: &[Entry]) -> Vec<Entry> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let mut ai = a.iter();
    let mut bi = b.iter();
    loop {
        match (ai.next(), bi.next()) {
            (Some(x), Some(y)) => {
                out.push(x.clone());
                out.push(y.clone());
            }
            (Some(x), None) => { out.push(x.clone()); }
            (None, Some(y)) => { out.push(y.clone()); }
            (None, None) => break,
        }
    }
    out
}

/// How many distinct sources appear in the entries?
pub fn distinct_sources(entries: &[Entry]) -> HashSet<&str> {
    entries.iter().map(|(e, _)| {
        let colon = e.find(':').unwrap_or(e.len());
        &e[..colon]
    }).collect()
}

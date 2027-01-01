#[path = "../../src/tree/packed/route.rs"]
mod route;

use std::collections::{BTreeMap, BTreeSet};
pub fn check(bytes: Vec<u8>, log: u8, rotate: bool) {
    let n = 1usize << (log % 13);
    let updates: BTreeMap<_, _> = bytes
        .iter()
        .enumerate()
        .map(|(i, v)| (format!("k{v}"), (i % 3 != 0).then_some(i)))
        .collect();
    let groups = route::schedule(&updates, n, rotate);
    let mut seen = BTreeMap::new();
    for (slot, rows) in &groups {
        assert!(*slot < n);
        for &(k, v) in rows {
            assert_eq!(*slot, route::slot(k, n));
            assert!(seen.insert(k.clone(), *v).is_none());
        }
    }
    assert_eq!(seen, updates);
    let expected: BTreeSet<_> = if rotate {
        (0..n).collect()
    } else {
        updates.keys().map(|k| route::slot(k, n)).collect()
    };
    assert_eq!(groups.keys().copied().collect::<BTreeSet<_>>(), expected);
}

#[path = "../../src/tree/packed/route.rs"]
mod route;
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
fn check(bytes: Vec<u8>, log: u8, rotate: bool) {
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
proptest! {
 #![proptest_config(ProptestConfig::with_cases(512))]
 #[test]fn routing(bytes in prop::collection::vec(any::<u8>(),0..256),log in 0u8..13,rotate in any::<bool>()){check(bytes,log,rotate)}
}
#[cfg(feature = "hegel-tests")]
#[hegel::test]
fn route_history(tc: hegel::TestCase) {
    use hegel::generators as gs;
    let bytes = tc.draw(gs::vecs(gs::integers::<u8>()));
    let log = tc.draw(gs::integers::<u8>());
    check(bytes, log, log & 1 == 1);
}

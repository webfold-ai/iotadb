//! Scheduling for packed projections. Normal commits enumerate only input keys.
//! Recipe changes must account for every old bucket, including omitted keys.
use std::collections::BTreeMap;
pub fn slot(k: &str, count: usize) -> usize {
    k.bytes().fold(2166136261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16777619)
    }) as usize
        % count
}
pub fn schedule<T>(
    updates: &BTreeMap<String, T>,
    count: usize,
    migrate: bool,
) -> BTreeMap<usize, Vec<(&String, &T)>> {
    let mut group = BTreeMap::<usize, Vec<_>>::new();
    if migrate {
        for i in 0..count {
            group.insert(i, Vec::new());
        }
    }
    for (k, v) in updates {
        group.entry(slot(k, count)).or_default().push((k, v));
    }
    group
}

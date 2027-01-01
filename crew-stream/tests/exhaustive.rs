//! Enumerate assignments of absent, deletion and upsert for six keys.
#[path = "../../src/tree/packed/route.rs"]
mod route;
use std::collections::BTreeMap;
#[test]
fn compare_with_full_partition() {
    let mut cases = 0;
    for n in [1, 2, 4, 8, 16, 64, 256] {
        for mut digits in 0..3usize.pow(6) {
            let mut edits = BTreeMap::new();
            for i in 0..6 {
                let op = digits % 3;
                digits /= 3;
                if op != 0 {
                    edits.insert(format!("k{i}"), (op == 2).then_some(i));
                }
            }
            for migrate in [false, true] {
                let expected = (0..n)
                    .filter_map(|b| {
                        let rows: Vec<_> = edits
                            .iter()
                            .filter(|(key, _)| {
                                let mut h = 0x811c9dc5u64;
                                for byte in key.bytes() {
                                    h = ((h ^ byte as u64) * 0x01000193) & 0xffffffff;
                                }
                                h as usize % n == b
                            })
                            .collect();
                        (migrate || !rows.is_empty()).then_some((b, rows))
                    })
                    .collect::<BTreeMap<_, _>>();
                assert_eq!(route::schedule(&edits, n, migrate), expected);
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 10206);
}

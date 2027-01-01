//! Run in a fresh working directory with first, then restart in a new process.
//! Companion to scripts/bench-cocoindex-crew.py. No interpreter startup in timing.
use iotadb::{open, seal_to_dir, tree::Tree, Lorelake};
use std::{collections::BTreeMap, path::Path, time::Instant};
fn main() {
    let path = Path::new("lake");
    let name = "projections/crew";
    let restart = match std::env::args().nth(1).as_deref() {
        Some("first") => false,
        Some("restart") => true,
        _ => panic!("first or restart"),
    };
    let mut data: BTreeMap<_, _> = (0..100)
        .map(|i| (i.to_string(), format!("a{i}|g{}", i / 10)))
        .collect();
    let start = Instant::now();
    let mut lake = if restart {
        open(64, 256, 1024, path).unwrap()
    } else {
        std::fs::create_dir(path).unwrap();
        let mut db = Lorelake::new(64, 256, 1024);
        db.commit_tree(name, &Tree::empty(), vec![]);
        db
    };
    let mut head = lake.resolve_ref(name).unwrap();
    for (i, (label, count)) in [
        ("initial", 100),
        ("repeat", 0),
        ("single", 1),
        ("group", 10),
        ("retract", 1),
        ("unsubscribe", 0),
        ("restart", 0),
    ]
    .into_iter()
    .enumerate()
    {
        match i {
            2 => {
                data.insert("7".into(), "b7|g0".into());
            }
            3 => {
                for n in 40..50 {
                    data.insert(n.to_string(), format!("a{n}|g4b"));
                }
            }
            4 => {
                data.insert("7".into(), "retracted|g0".into());
            }
            5 => {
                data.remove("45");
            }
            _ => {}
        }
        if restart != (i == 6) {
            continue;
        }
        let t = if restart || i == 0 {
            start
        } else {
            Instant::now()
        };
        let mut changes = BTreeMap::new();
        for (k, v) in &data {
            let mut pin = [0; 32];
            pin[..v.len()].copy_from_slice(v.as_bytes());
            changes.insert(k.clone(), Some(pin));
        }
        if i >= 5 {
            changes.insert("45".into(), None);
        }
        let report = lake
            .project_changes("crew", &head, [1; 32], &changes, |k| {
                Ok::<_, ()>(data[k].as_bytes().to_vec())
            })
            .unwrap();
        if head != report.version {
            seal_to_dir(&lake, path).unwrap();
        }
        let elapsed = t.elapsed().as_secs_f64() * 1000.;
        assert_eq!(report.produced.len(), count);
        assert_eq!(report.retired.len(), usize::from(i == 5));
        head = report.version;
        let tree = lake.tree_at(&head).unwrap();
        assert_eq!(tree.entries().len(), 1 + data.len() * 2);
        for (key, v) in &data {
            let entry = tree.get(&format!("targets/{key}")).unwrap();
            let mut bytes = vec![];
            assert!(lake.read_chunk_into(&entry.blob, &mut bytes));
            assert_eq!(bytes, v.as_bytes());
        }
        println!("{label} {count} {elapsed:.3}");
    }
}

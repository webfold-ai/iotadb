//! Uses a real temporary filesystem, then reopens with the stock reader.
use iotadb::{
    open,
    tree::{packed, Tree},
    Lorelake,
};
use std::{collections::BTreeMap, fs};

fn empty() -> (Lorelake, String) {
    let mut lake = Lorelake::new(64, 256, 1024);
    lake.commit_tree("packs/test", &Tree::empty(), vec![]);
    let head = lake.resolve_ref("packs/test").unwrap();
    (lake, head)
}

#[test]
fn startup() {
    let values: BTreeMap<_, _> = (0..4100)
        .map(|i| (format!("k{i}"), format!("v{i}")))
        .collect();
    let (mut db, start) = empty();
    let seed = |lake: &mut Lorelake, head: &str, inputs: &BTreeMap<String, String>, density: usize| {
        packed::seed(lake, "test", head, [4; 32], inputs, density,
            |v| [v.len() as u8; 32], String::as_bytes)
    };
    assert!(seed(&mut db, &start, &values, 0).is_err());
    let bad = BTreeMap::from([("../bad".into(), "bad".into())]);
    assert!(seed(&mut db, &start, &bad, 512).is_err());
    let large = BTreeMap::from([("large".into(), "x".repeat(4194304))]);
    assert!(seed(&mut db, &start, &large, 512).is_err());
    assert_eq!(db.resolve_ref("packs/test").unwrap(), start);
    let h = seed(&mut db, &start, &values, 512).unwrap().version;
    assert!(seed(&mut db, &start, &values, 512).is_err());
    assert!(seed(&mut db, &h, &values, 512).is_err());

    let (mut previous, base) = empty();
    let changes = values.iter()
        .map(|(k, v)| (k.clone(), Some([v.len() as u8; 32])))
        .collect();
    let legacy = packed::project(&mut previous, "test", &base, [4; 32], &changes,
        |k| Ok::<_, ()>(values[k].as_bytes().to_vec())).unwrap();
    assert_eq!(h, legacy.version);

    let dir = std::env::temp_dir().join(format!("crew-startup-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("chunks"), b"blocked").unwrap();
    assert!(crew_stream::seal::publish(&db, &dir).is_err());
    assert!(!dir.join("refs").exists());
    fs::remove_file(dir.join("chunks")).unwrap();
    crew_stream::seal::publish(&db, &dir).unwrap();
    let mut db = open(64, 256, 1024, &dir).unwrap();
    assert_eq!(db.resolve_ref("packs/test").unwrap(), h);
    let edits = BTreeMap::from([("k1".into(), None), ("k2".into(), Some([99; 32]))]);
    let next = packed::project(&mut db, "test", &h, [4; 32], &edits, |k| {
        assert_eq!(k, "k2");
        Ok::<_, ()>(b"latest".to_vec())
    }).unwrap();
    crew_stream::seal::publish(&db, &dir).unwrap();
    let reopened = open(64, 256, 1024, &dir).unwrap();
    assert_eq!(reopened.resolve_ref("packs/test").unwrap(), next.version);
    let mut count = 0;
    packed::visit(&reopened, "test", &next.version, |k, v| {
        assert_ne!(k, "k1");
        assert_eq!(v, if k == "k2" { &b"latest"[..] } else { values[k].as_bytes() });
        count += 1;
    }).unwrap();
    assert_eq!(count, values.len() - 1);
    fs::remove_dir_all(dir).unwrap();
}

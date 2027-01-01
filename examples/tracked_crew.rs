use iotadb::{
    tree::{Mode, Tree},
    Lorelake,
};
fn main() {
    let mut l = Lorelake::new(64, 256, 1024);
    let mut out = l.commit_tree("tracked/team", &Tree::empty(), vec![]);
    let mut src = l.commit_tree("main", &Tree::empty(), vec![]);
    for (file, data, recipe, dirty) in [
        ("a", "one", 1, true),
        ("b", "other", 1, false),
        ("absent", "arrived", 1, true),
        ("a", "two", 1, true),
        ("b", "x", 2, true),
    ] {
        let mut edit = l.begin_tree_changes("main", &src).unwrap();
        edit.put(&mut l, file, data.as_bytes(), Mode::Blob).unwrap();
        src = l.publish_tree_changes(&edit).unwrap();
        let (next, changed) = l
            .project_tracked("team", &out, &src, [recipe; 32], |input| {
                assert!(dirty);
                let mut value = input.read("a")?.unwrap();
                value.extend(input.read("absent")?.unwrap_or_default());
                Ok(value)
            })
            .unwrap();
        assert_eq!(changed, dirty);
        out = next;
    }
    assert_eq!(l.checkout_path(&out, "output").unwrap(), b"twoarrived");
    println!("tracked passed")
}

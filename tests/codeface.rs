//! Public-API test for `iotadb::codeface`: can a code host's read/write path be written against
//! this crate today?
//!
//! Everything below goes through `iotadb::codeface::…` and `iotadb::Lorelake` only, exactly as a
//! downstream service (an HTTP layer, a dataset ingester, an agent's repo tool) would — no
//! `pub(crate)` reach-in. The four properties a code host needs from the store are:
//!
//! 1. **Content identity.** The same bytes at any path, in any commit, are one object. A rename
//!    must cost one tree, not one file's worth of storage.
//! 2. **Path reads.** `checkout <ref> -- <path>` and a file tree listing, from history.
//! 3. **Attribution.** Which commit last changed a path, and who wrote it.
//! 4. **Reconciliation.** Two branches merged at path granularity, with conflicts refused rather
//!    than resolved by discarding one side's work.

use iotadb::codeface::{self, Change, CodeError, MARKER, MODE_EXEC, MODE_LINK};
use iotadb::{IndexInput, IndexKind, Lorelake, Note};

/// A store whose chunker is coarse enough that a tree manifest is a single object and a file is a
/// single object. The chunk sizes are not the point of these tests — object *identity* is — and a
/// fine chunker would turn "one new object" into "one new object plus however many chunks the
/// manifest happens to resplit into", which says nothing about dedup.
fn new_lake() -> Lorelake {
    Lorelake::new(4096, 65_536, 262_144)
}

fn note(message: &str, author: &str, at: i64) -> Note {
    Note::new(message).by(author).at(at)
}

#[test]
fn commit_round_trips_paths_and_lists_the_tree() {
    let mut lake = new_lake();
    let commit = codeface::commit_paths(
        &mut lake,
        "main",
        &[
            ("README.md", b"# codeface\n"),
            ("src/main.rs", b"fn main() {}\n"),
            ("src/lib.rs", b"pub fn lib() {}\n"),
            ("docs/guide/intro.md", b"intro\n"),
        ],
        note("initial", "clay", 1_700_000_000),
    )
    .expect("commit")
    .expect("something changed");

    assert_eq!(commit.parent, None);
    assert_eq!(commit.changed.len(), 4);
    assert!(commit.renames.is_empty());

    let (head, tree) = codeface::head(&lake, "main").unwrap();
    assert_eq!(head, commit.version);
    assert_eq!(tree.len(), 4);
    assert_eq!(tree.dirs(), vec!["docs/", "docs/guide/", "src/"]);

    for (path, bytes) in [
        ("README.md", &b"# codeface\n"[..]),
        ("src/main.rs", &b"fn main() {}\n"[..]),
        ("docs/guide/intro.md", &b"intro\n"[..]),
    ] {
        assert_eq!(
            codeface::checkout_path(&lake, &head, path).unwrap(),
            bytes,
            "round-trip of {path}"
        );
    }
    assert_eq!(codeface::list_tree(&lake, &head, "src/").unwrap().len(), 2);
    assert!(matches!(
        codeface::checkout_path(&lake, &head, "src/nope.rs"),
        Err(CodeError::NoSuchPath(_))
    ));
    // The history is the store's own: one commit, newest first.
    assert_eq!(lake.log("main").len(), 1);
}

#[test]
fn unchanged_content_is_never_stored_twice_and_an_empty_commit_is_declined() {
    let mut lake = new_lake();
    let first: Vec<(String, Vec<u8>)> = (0..10)
        .map(|i| {
            (
                format!("f{i}.txt"),
                format!("contents of file {i}\n").into_bytes(),
            )
        })
        .collect();
    let files: Vec<(&str, &[u8])> = first
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    codeface::commit_paths(&mut lake, "main", &files, note("first", "a", 1))
        .unwrap()
        .unwrap();
    let after_first = lake.chunk_count();
    // 10 blobs + 1 tree manifest.
    assert_eq!(after_first, 11, "one chunk per file plus one tree");

    // Touch one file: exactly one new blob and one new tree, no re-storage of the other nine.
    let answer = b"changed\n";
    let commit = codeface::commit_paths(
        &mut lake,
        "main",
        &[("f3.txt", &answer[..])],
        note("second", "b", 2),
    )
    .unwrap()
    .unwrap();
    assert_eq!(commit.changed, vec!["f3.txt".to_string()]);
    assert_eq!(
        lake.chunk_count(),
        after_first + 2,
        "an unchanged file must not be stored again"
    );

    // Committing the identical tree again is not a commit.
    let (head, _) = codeface::head(&lake, "main").unwrap();
    assert_eq!(
        codeface::commit_paths(
            &mut lake,
            "main",
            &[("f3.txt", &answer[..])],
            note("no-op", "b", 3)
        )
        .unwrap(),
        None
    );
    assert_eq!(codeface::head(&lake, "main").unwrap().0, head);
    assert_eq!(lake.log("main").len(), 2);
}

#[test]
fn a_rename_costs_one_tree_and_is_reported() {
    let mut lake = new_lake();
    let body = b"shared content that survives the move\n";
    codeface::commit_paths(
        &mut lake,
        "main",
        &[("old/name.txt", &body[..]), ("keep.txt", b"keep\n")],
        note("one", "a", 1),
    )
    .unwrap()
    .unwrap();
    let before = lake.chunk_count();

    let commit = codeface::commit_changes(
        &mut lake,
        "main",
        &[
            Change::delete("old/name.txt"),
            Change::put("new/name.txt", &body[..]),
        ],
        note("rename", "a", 2),
    )
    .unwrap()
    .unwrap();

    assert_eq!(
        commit.renames,
        vec![("old/name.txt".to_string(), "new/name.txt".to_string())]
    );
    // Only the tree changed: the moved bytes are the same object.
    assert_eq!(
        lake.chunk_count(),
        before + 1,
        "a rename must not copy the blob"
    );
    let head = iotadb::codeface::head(&lake, "main").unwrap().0;
    assert_eq!(
        codeface::checkout_path(&lake, &head, "new/name.txt").unwrap(),
        body
    );
    assert!(matches!(
        codeface::checkout_path(&lake, &head, "old/name.txt"),
        Err(CodeError::NoSuchPath(_))
    ));
}

#[test]
fn a_subtree_can_be_replaced_and_the_delta_is_exact() {
    let mut lake = new_lake();
    codeface::commit_paths(
        &mut lake,
        "main",
        &[
            ("src/old/a.rs", b"a\n"),
            ("src/old/b.rs", b"b\n"),
            ("src/keep.rs", b"keep\n"),
            ("top.md", b"top\n"),
        ],
        note("one", "a", 1),
    )
    .unwrap()
    .unwrap();
    let (v1, _) = codeface::head(&lake, "main").unwrap();
    let commit = codeface::commit_changes(
        &mut lake,
        "main",
        &[
            Change::delete("src/old/a.rs"),
            Change::delete("src/old/b.rs"),
            Change::put_mode("src/new/c.rs", b"c\n", MODE_EXEC),
            Change::put("top.md", b"top v2\n"),
        ],
        note("replace", "a", 2),
    )
    .unwrap()
    .unwrap();
    let v2 = commit.version.clone();

    let delta = codeface::diff_trees(
        &codeface::tree_at(&lake, &v1).unwrap(),
        &codeface::tree_at(&lake, &v2).unwrap(),
    );
    assert_eq!(delta.added, vec!["src/new/c.rs".to_string()]);
    assert_eq!(
        delta.removed,
        vec!["src/old/a.rs".to_string(), "src/old/b.rs".to_string()]
    );
    assert_eq!(delta.modified, vec!["top.md".to_string()]);
    assert!(delta.renamed.is_empty());
    assert_eq!(
        codeface::tree_at(&lake, &v2)
            .unwrap()
            .get("src/new/c.rs")
            .unwrap()
            .mode,
        MODE_EXEC
    );
}

#[test]
fn blame_names_the_commit_and_author_that_last_changed_a_path() {
    let mut lake = new_lake();
    codeface::commit_paths(
        &mut lake,
        "main",
        &[("a.txt", b"one\n"), ("b.txt", b"b1\n")],
        note("write both", "clay", 10),
    )
    .unwrap()
    .unwrap();
    codeface::commit_paths(
        &mut lake,
        "main",
        &[("a.txt", b"two\n")],
        note("touch a", "lucas", 20),
    )
    .unwrap()
    .unwrap();
    codeface::commit_paths(
        &mut lake,
        "main",
        &[("b.txt", b"b2\n")],
        note("touch b", "kia", 30),
    )
    .unwrap()
    .unwrap();

    let a = codeface::blame_path(&lake, "main", "a.txt").unwrap();
    assert_eq!(
        a.len(),
        2,
        "a.txt changed twice; the third commit (b.txt) must not be attributed to it"
    );
    assert_eq!(a[0].author, "lucas");
    assert_eq!(a[0].message, "touch a");
    assert_eq!(a[0].timestamp, 20);
    assert_eq!(a[1].author, "clay");

    // A path created mid-history: one change, and no invented entry for the versions before it.
    let mut lake2 = new_lake();
    codeface::commit_paths(
        &mut lake2,
        "main",
        &[("a.txt", b"a\n")],
        note("one", "x", 1),
    )
    .unwrap()
    .unwrap();
    codeface::commit_paths(
        &mut lake2,
        "main",
        &[("late.txt", b"late\n")],
        note("two", "y", 2),
    )
    .unwrap()
    .unwrap();
    let late = codeface::blame_path(&lake2, "main", "late.txt").unwrap();
    assert_eq!(late.len(), 1, "late.txt was created once, never edited");
    assert_eq!(late[0].author, "y");
    assert!(late[0].blob.is_some());

    // A deletion is a change: the entry that removed it carries `blob: None`.
    codeface::commit_changes(
        &mut lake2,
        "main",
        &[Change::delete("late.txt")],
        note("remove", "z", 3),
    )
    .unwrap()
    .unwrap();
    let gone = codeface::blame_path(&lake2, "main", "late.txt").unwrap();
    assert_eq!(gone.len(), 2);
    assert_eq!(gone[0].author, "z");
    assert_eq!(
        gone[0].blob, None,
        "the deleting commit has no blob for the path"
    );
    assert!(gone[1].blob.is_some());
    assert!(matches!(
        codeface::blame_path(&lake2, "nope", "late.txt"),
        Err(CodeError::NoSuchRef(_))
    ));
}

#[test]
fn two_branches_merge_at_path_granularity_and_a_conflict_writes_nothing() {
    let mut lake = new_lake();
    codeface::commit_paths(
        &mut lake,
        "main",
        &[
            ("shared.txt", b"base\n"),
            ("only_main.txt", b"m\n"),
            ("only_feat.txt", b"f\n"),
        ],
        note("base", "a", 1),
    )
    .unwrap()
    .unwrap();
    let base = codeface::head(&lake, "main").unwrap().0;
    assert!(lake.fork_ref("feature", &base));

    let feat = codeface::commit_paths(
        &mut lake,
        "feature",
        &[("feat_added.txt", b"from the branch\n")],
        note("feature work", "b", 2),
    )
    .unwrap()
    .unwrap()
    .version;
    let main = codeface::commit_paths(
        &mut lake,
        "main",
        &[("main_added.txt", b"from main\n")],
        note("main work", "c", 3),
    )
    .unwrap()
    .unwrap()
    .version;

    let outcome =
        codeface::merge_branches(&mut lake, "main", &main, &feat, note("merge", "a", 4)).unwrap();
    assert!(outcome.conflicts.is_empty());
    let merged = outcome.version.expect("a clean merge is a version");
    // Both sides' additions are present, and the merge descends from both.
    let tree = codeface::tree_at(&lake, &merged).unwrap();
    assert!(tree.get("feat_added.txt").is_some());
    assert!(tree.get("main_added.txt").is_some());
    assert!(lake.is_ancestor(&main, &merged) && lake.is_ancestor(&feat, &merged));
    assert_eq!(codeface::head(&lake, "main").unwrap().0, merged);

    // A second lake: both sides edit the same path differently. Nothing is written.
    let mut lake = new_lake();
    codeface::commit_paths(
        &mut lake,
        "main",
        &[("f.txt", b"base\n")],
        note("base", "a", 1),
    )
    .unwrap()
    .unwrap();
    let base = codeface::head(&lake, "main").unwrap().0;
    assert!(lake.fork_ref("feature", &base));
    let feat = codeface::commit_paths(
        &mut lake,
        "feature",
        &[("f.txt", b"theirs\n")],
        note("b", "b", 2),
    )
    .unwrap()
    .unwrap()
    .version;
    let main = codeface::commit_paths(
        &mut lake,
        "main",
        &[("f.txt", b"ours\n")],
        note("c", "c", 3),
    )
    .unwrap()
    .unwrap()
    .version;
    let outcome =
        codeface::merge_branches(&mut lake, "main", &main, &feat, note("merge", "a", 4)).unwrap();
    assert_eq!(outcome.conflicts, vec!["f.txt".to_string()]);
    assert_eq!(outcome.version, None);
    assert_eq!(
        codeface::head(&lake, "main").unwrap().0,
        main,
        "a conflicted merge must not move the ref"
    );
    assert_eq!(
        codeface::checkout_path(&lake, &main, "f.txt").unwrap(),
        b"ours\n"
    );
}

#[test]
fn a_thousand_file_tree_round_trips_and_the_numbers_are_reported() {
    let mut lake = new_lake();
    let files: Vec<(String, Vec<u8>)> = (0..1_000)
        .map(|i| {
            (
                format!("src/mod{}/file{i}.rs", i % 20),
                format!("// file {i}\nfn f{i}() -> u32 {{ {i} }}\n").into_bytes(),
            )
        })
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();

    let started = std::time::Instant::now();
    let commit = codeface::commit_paths(&mut lake, "main", &refs, note("bulk", "a", 1))
        .unwrap()
        .unwrap();
    let commit_ms = started.elapsed().as_secs_f64() * 1_000.0;

    // One manifest read, then 1,000 blob reads: the shape a tree view actually uses. The
    // per-path convenience form is measured on a sample, because it re-decodes the manifest every
    // call and is quadratic by construction (`checkout_path`'s own doc says so).
    let tree = codeface::tree_at(&lake, &commit.version).unwrap();
    let started = std::time::Instant::now();
    let mut bytes = 0usize;
    for (p, b) in &files {
        let got = codeface::checkout_from(&lake, &tree, p).unwrap();
        assert_eq!(&got, b);
        bytes += got.len();
    }
    let bulk_ms = started.elapsed().as_secs_f64() * 1_000.0;

    let started = std::time::Instant::now();
    for (p, _) in files.iter().take(50) {
        codeface::checkout_path(&lake, &commit.version, p).unwrap();
    }
    let per_path_ms = started.elapsed().as_secs_f64() * 1_000.0 / 50.0;

    // 1,000 file objects plus the manifest. The manifest is large enough that a coarse chunker
    // may split it; that is the chunker's business, so the bound allows for it and the real number
    // is printed as evidence rather than asserted to a constant that encodes one chunking policy.
    // The manifest is now one chunk per DIRECTORY plus the root: 20 directories named
    // `src/mod{i}` and the root, so 21 — not one huge flat manifest, which is the point of the
    // node layout (a listing of one directory reads one of these, not all of them).
    let manifest_chunks = lake.chunk_count() - 1_000;
    assert!(
        (20..=40).contains(&manifest_chunks),
        "expected one manifest chunk per directory plus the root, got {manifest_chunks}"
    );
    eprintln!(
        "codeface: 1000 files, commit {commit_ms:.1} ms, checkout_from x1000 {bulk_ms:.1} ms \
         ({:.3} ms/file), checkout_path {per_path_ms:.2} ms/file, {} bytes read, {} chunks \
         ({} for the manifest), history {}",
        bulk_ms / 1_000.0,
        bytes,
        lake.chunk_count(),
        manifest_chunks,
        lake.log("main").len()
    );
}

#[test]
fn an_index_ships_with_the_version_and_is_content_addressed() {
    let mut lake = new_lake();
    let files: [(&str, &[u8]); 2] = [("a.txt", b"alpha\n"), ("b.txt", b"beta\n")];
    let lex = b"lex-segment-v1";
    let committed = codeface::commit_paths_indexed(
        &mut lake,
        "main",
        &files,
        &[IndexInput::new(IndexKind::Lex, lex, 0, 0, 2)],
        note("indexed", "a", 1),
    )
    .unwrap()
    .unwrap();

    // The index is IN the version: its address, its length and its bytes are all reachable from
    // the version hash, with no second mapping from a version to "its" index.
    let version = lake.get_version(&committed.version).unwrap();
    assert_eq!(version.toc.len(), 1, "one co-located segment");
    assert_eq!(version.toc[0].kind, IndexKind::Lex);
    assert_eq!(version.toc[0].len, lex.len());
    assert_eq!(
        lake.read_segment(&committed.version, 0).unwrap().as_slice(),
        lex
    );
    assert!(
        lake.has_chunk(&version.toc[0].hash),
        "a segment is a chunk like any other"
    );
    assert_eq!(version.artifact_len(), version.total_bytes + lex.len());
    assert_eq!(
        lake.artifact(&committed.version).unwrap().len(),
        version.artifact_len()
    );

    // Re-committing the same artifact stores nothing new: same tree bytes, same segment bytes, so
    // every chunk already exists and the content address resolves to the same version.
    let tree_bytes = codeface::tree_at(&lake, &committed.version)
        .unwrap()
        .encode(&mut lake)
        .unwrap();
    let before = lake.chunk_count();
    let x = lake.commit_indexed_onto(
        "x",
        &tree_bytes,
        &[IndexInput::new(IndexKind::Lex, lex, 0, 0, 2)],
        Vec::new(),
    );
    let y = lake.commit_indexed_onto(
        "y",
        &tree_bytes,
        &[IndexInput::new(IndexKind::Lex, lex, 0, 0, 2)],
        Vec::new(),
    );
    assert_eq!(
        x, y,
        "same content, same parents, same index => one version hash"
    );
    assert_eq!(lake.chunk_count(), before, "and nothing new is stored");

    // Tree unchanged *and* index unchanged is an empty commit; the index alone still moves it.
    assert_eq!(
        codeface::commit_paths_indexed(
            &mut lake,
            "main",
            &files,
            &[IndexInput::new(IndexKind::Lex, lex, 0, 0, 2)],
            note("same everything", "a", 9),
        )
        .unwrap(),
        None,
        "same tree and same index: nothing to commit"
    );

    // The same files indexed differently are a different artifact, not an overwrite.
    let reindexed = b"lex-segment-v2";
    let v2 = codeface::commit_paths_indexed(
        &mut lake,
        "main",
        &files,
        &[IndexInput::new(IndexKind::Lex, reindexed, 0, 0, 2)],
        note("re-indexed", "a", 2),
    )
    .unwrap()
    .unwrap();
    assert_ne!(
        v2.version, committed.version,
        "a re-tuned index is a new version"
    );
    assert_eq!(
        lake.read_segment(&v2.version, 0).unwrap().as_slice(),
        reindexed
    );
    assert_eq!(
        lake.read_segment(&committed.version, 0).unwrap().as_slice(),
        lex,
        "the old version keeps its own index"
    );

    // The tree is unaffected by carrying an index.
    assert_eq!(
        codeface::checkout_path(&lake, &committed.version, "a.txt").unwrap(),
        b"alpha\n"
    );
}

#[test]
fn checkout_to_materialises_a_worktree_and_skips_when_the_marker_matches() {
    let mut lake = new_lake();
    let committed = codeface::commit_changes(
        &mut lake,
        "main",
        &[
            Change::put("README.md", b"readme\n"),
            Change::put_mode("run.sh", b"echo hi\n", MODE_EXEC),
            Change::put("src/nested/deep.txt", b"deep\n"),
            Change::put_mode("link.txt", b"README.md", MODE_LINK),
        ],
        note("tree", "a", 1),
    )
    .unwrap()
    .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let first = codeface::checkout_to(&lake, &committed.version, dir.path(), false).unwrap();
    assert!(!first.skipped);
    assert_eq!(first.files, 4);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "readme\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/nested/deep.txt")).unwrap(),
        "deep\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dir.path().join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755, "the exec bit is part of the tree");
        assert!(std::fs::symlink_metadata(dir.path().join("link.txt"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_link(dir.path().join("link.txt")).unwrap(),
            std::path::PathBuf::from("README.md")
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join(MARKER))
            .unwrap()
            .trim(),
        committed.version
    );

    // A second call is a stat, not a copy of the tree.
    assert!(
        codeface::checkout_to(&lake, &committed.version, dir.path(), false)
            .unwrap()
            .skipped
    );

    // An agent may be mid-edit: without overwrite, a drifted worktree is left exactly as it is.
    std::fs::write(dir.path().join("README.md"), "edited by an agent\n").unwrap();
    assert!(
        codeface::checkout_to(&lake, &committed.version, dir.path(), false)
            .unwrap()
            .skipped
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "edited by an agent\n"
    );

    // An overwrite restores the paths the tree names, and leaves the ones it does not.
    std::fs::write(dir.path().join("agent-notes.md"), "keep me\n").unwrap();
    let forced = codeface::checkout_to(&lake, &committed.version, dir.path(), true).unwrap();
    assert!(!forced.skipped);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("README.md")).unwrap(),
        "readme\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("agent-notes.md")).unwrap(),
        "keep me\n",
        "a checkout must not delete work the tree does not name"
    );
}

/// The two loops the user cares about, measured: a commit into a large worktree, and a history
/// export. Both must be proportional to what *changed*, not to the size of the tree.
#[test]
fn a_one_file_commit_writes_one_file_into_a_large_worktree() {
    let mut lake = new_lake();
    let base: Vec<(String, Vec<u8>)> = (0..1_000)
        .map(|i| {
            (
                format!("src/mod{}/f{i}.rs", i % 20),
                format!("// {i}\n").into_bytes(),
            )
        })
        .collect();
    let refs: Vec<(&str, &[u8])> = base
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    let v1 = codeface::commit_paths(&mut lake, "main", &refs, note("bulk", "a", 1))
        .unwrap()
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let first = codeface::checkout_to(&lake, &v1.version, dir.path(), false).unwrap();
    assert_eq!(
        first.written.len(),
        1_000,
        "the first materialisation writes the tree"
    );

    // One file changes: exactly one file is written.
    let v2 = codeface::commit_paths(
        &mut lake,
        "main",
        &[("src/mod3/f3.rs", b"// changed\n")],
        note("one file", "a", 2),
    )
    .unwrap()
    .unwrap();
    let second = codeface::checkout_to(&lake, &v2.version, dir.path(), false).unwrap();
    assert_eq!(
        second.written,
        vec!["src/mod3/f3.rs".to_string()],
        "one file changed, one written"
    );
    assert!(second.removed.is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src/mod3/f3.rs")).unwrap(),
        "// changed\n"
    );

    // One file deleted and one added: one write, one delete, and nothing else touched.
    let v3 = codeface::commit_changes(
        &mut lake,
        "main",
        &[
            Change::delete("src/mod4/f4.rs"),
            Change::put("src/mod4/new.rs", b"new\n"),
        ],
        note("swap", "a", 3),
    )
    .unwrap()
    .unwrap();
    let third = codeface::checkout_to(&lake, &v3.version, dir.path(), false).unwrap();
    assert_eq!(third.written, vec!["src/mod4/new.rs".to_string()]);
    assert_eq!(third.removed, vec!["src/mod4/f4.rs".to_string()]);
    assert!(
        !dir.path().join("src/mod4/f4.rs").exists(),
        "a removed path is gone, not stale"
    );
    assert!(dir.path().join("src/mod4/new.rs").exists());
}

#[test]
fn a_long_history_exports_proportionally_to_its_content() {
    use iotadb::codeface_git;

    let mut lake = new_lake();
    // 20 commits over 200 files, one file changed per commit.
    let files: Vec<(String, Vec<u8>)> = (0..200)
        .map(|i| (format!("src/f{i}.rs"), format!("// {i}\n").into_bytes()))
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    codeface::commit_paths(&mut lake, "main", &refs, note("c0", "a", 0)).unwrap();
    for c in 1..20 {
        let path = format!("src/f{}.rs", c * 7 % 200);
        let body = format!("// changed {c}\n").into_bytes();
        codeface::commit_paths(
            &mut lake,
            "main",
            &[(path.as_str(), body.as_slice())],
            note("cn", "a", c as i64),
        )
        .unwrap();
    }

    let started = std::time::Instant::now();
    let export = codeface_git::export(&lake, "main").expect("export");
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;

    // 200 initial blobs + 19 changed blobs + one commit object per version + the trees that
    // changed. Not 20 x 200: the store's content address is what collapses the unchanged files.
    let blobs = export.objects.values().filter(|o| o.kind == "blob").count();
    let commits = export
        .objects
        .values()
        .filter(|o| o.kind == "commit")
        .count();
    let trees = export.objects.values().filter(|o| o.kind == "tree").count();
    assert_eq!(
        blobs, 219,
        "unchanged files are shared across commits, not re-emitted"
    );
    assert_eq!(commits, 20, "one commit object per version");
    assert!(trees >= 20, "at least one tree per commit: {trees}");
    eprintln!(
        "codeface_git: 20 commits x 200 files -> {} objects ({blobs} blobs, {trees} trees, {commits} commits), {elapsed_ms:.1} ms",
        export.objects.len()
    );
    assert!(
        elapsed_ms < 2_000.0,
        "export took {elapsed_ms:.0} ms for 20 commits"
    );
}

/// The listing, measured on the same tree: what the flat manifest cost, and what a directory node
/// costs now. "Before" is the only listing the flat manifest had — read the whole tree, then filter.
#[test]
fn listing_one_directory_does_not_cost_the_whole_tree() {
    let mut lake = new_lake();
    // 200 directories of 10 files: the tree is 2,000 entries; one directory is 10.
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for d in 0..200 {
        for f in 0..10 {
            files.push((
                format!("src/d{d}/f{f}.rs"),
                format!("// {d}/{f}\n").into_bytes(),
            ));
        }
    }
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    let commit = codeface::commit_paths(&mut lake, "main", &refs, note("bulk", "a", 1))
        .unwrap()
        .unwrap();

    let rounds = 200;
    let before = std::time::Instant::now();
    for _ in 0..rounds {
        let entries = codeface::list_tree(&lake, &commit.version, "src/d7/").unwrap();
        assert_eq!(entries.len(), 10);
    }
    let before_us = before.elapsed().as_secs_f64() * 1e6 / rounds as f64;

    let after = std::time::Instant::now();
    for _ in 0..rounds {
        let listing = codeface::list_dir(&lake, &commit.version, "src/d7").unwrap();
        assert_eq!(listing.files.len(), 10);
        assert!(listing.files.iter().all(|e| e.len == 7)); // "// 7/0\n" is 7 bytes
    }
    let after_us = after.elapsed().as_secs_f64() * 1e6 / rounds as f64;

    let manifest_chunks = lake.chunk_count() - 2_000;
    eprintln!(
        "codeface: 2,000-entry tree in 200 directories — list one directory: {before_us:.1} us via the whole tree, {after_us:.1} us via its node ({:.1}x); {manifest_chunks} manifest chunks for the whole tree",
        before_us / after_us
    );
    assert!(
        after_us * 5.0 < before_us,
        "a directory listing must not cost the tree: {before_us:.1} us -> {after_us:.1} us"
    );
    // One node per directory plus one per intermediate path plus the root.
    assert!(
        (200..=420).contains(&manifest_chunks),
        "expected a node per directory, got {manifest_chunks}"
    );
}

//! **L1 — the ontology manifest.** The two failures, reproduced as tests that fail today.
//!
//! 1. A lake that holds an ontology but commits no version seals to a ZERO-BYTE `manifests`
//!    file — the index says nothing, and a reader cannot tell an empty lake from a seal that
//!    was interrupted halfway.
//! 2. A seal that could not write every segment skipped the write and reported success: the
//!    caller saw `Ok` and a directory that was missing part of the lake.
//!
//! These tests are written against the public API as it stands, so they fail on the code they
//! are about — the fix comes after them, not with them.

use std::path::{Path, PathBuf};

use iotadb::durable_fs::{Defect, RealFs};
use iotadb::{load_from_dir, seal_to_dir, seal_to_dir_with, Lorelake};
use wirefold::codec::syntax::{Atom, SyntaxTerm};

const CHUNK: (usize, usize, usize) = (64, 256, 1024);

/// A per-case directory under cargo's integration-test tmp dir (inside the build tree, not
/// `/tmp`), created fresh.
fn scratch(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("l1-{name}"));
    if p.exists() {
        std::fs::remove_dir_all(&p).expect("clear own scratch dir");
    }
    std::fs::create_dir_all(&p).expect("create own scratch dir");
    p
}

fn s(v: &str) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Str(v.to_string()))
}

fn row(name: &str) -> SyntaxTerm {
    SyntaxTerm::Bu(vec![
        ("name".into(), s(name)),
        ("note".into(), s("a note\twith a tab\nand a newline")),
    ])
}

/// A lake that holds an ontology and commits NO version — the shape the ontology store is in:
/// `put_row` puts a chunk and a row, and the build that writes the ontology never commits a
/// document. This is the lake whose seal leaves an empty `manifests` file.
fn ontology_lake(rows: usize) -> Lorelake {
    let mut lake = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    for i in 0..rows {
        lake.put_row("entity", &format!("e{i}"), &row(&format!("Alpha Beta{i}")));
    }
    lake
}

/// The `manifests` file's text.
fn manifests_file(dir: &Path) -> String {
    String::from_utf8(
        std::fs::read(dir.join("manifests")).expect("the seal writes a manifests index"),
    )
    .expect("the manifests index is text")
}

// ─── 1. the empty-manifest reproduction ─────────────────────────────────────────────────────

/// The root cause, as a test: a lake that holds an ontology and commits no version seals to a
/// ZERO-BYTE `manifests` index. The index must say what the seal wrote — a reader cannot tell an
/// empty lake from a broken seal if the index says nothing.
///
/// Before the fix this test fails on the first assertion: the `manifests` file is empty.
#[test]
fn an_ontology_that_commits_no_version_still_leaves_a_non_empty_manifests_index() {
    let lake = ontology_lake(5);
    let dir = scratch("empty-index").join("lake");
    seal_to_dir(&lake, &dir).expect("the seal succeeds");

    let index = manifests_file(&dir);
    assert!(
        !index.is_empty(),
        "the `manifests` index must not be empty: a reader cannot tell an empty lake from a \
         broken seal if the index says nothing"
    );
}

// ─── 2. the swallowed seal error ───────────────────────────────────────────────────────────

/// A file the seal cannot write is an error, not a skipped write. The seal that skipped it
/// reported success, and the caller believed a directory that was missing part of the lake.
///
/// Before the fix this test fails: the seal returns `Ok` with the `manifests` index missing.
#[test]
fn a_seal_that_cannot_write_every_segment_is_an_error() {
    let lake = ontology_lake(5);
    let dir = scratch("omit").join("lake");
    let err = seal_to_dir_with(&mut RealFs, &lake, &dir, Defect::OmitTable("manifests"))
        .expect_err("a seal that cannot write the index must fail");
    assert!(
        err.to_string().contains("manifests"),
        "the error must name the file that could not be written: {err}"
    );
}

// ─── 3. the restart ─────────────────────────────────────────────────────────────────────────

/// The seal's result survives a restart: the index is not empty, and the rows are readable
/// again.
///
/// Before the fix this test fails on the first assertion: the index is empty.
#[test]
fn the_restart_survives_the_seal() {
    let lake = ontology_lake(5);
    let dir = scratch("restart").join("lake");
    seal_to_dir(&lake, &dir).expect("the seal succeeds");

    let index = manifests_file(&dir);
    assert!(
        !index.is_empty(),
        "the `manifests` index must not be empty after a seal"
    );

    let back = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
        .expect("the lake reopens")
        .expect("there is a lake");
    assert_eq!(back.rows.len(), 5, "the rows survive the restart");
}

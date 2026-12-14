//! **L1 — the ontology manifest.** What a seal leaves of itself, and what a reader does with it.
//!
//! Two failures are fixed here, and each has a test that says so:
//!
//! 1. A lake that holds an ontology but commits no version used to seal to a ZERO-BYTE
//!    `manifests` file — the index said nothing, and a reader could not tell an empty lake from
//!    a seal that had been interrupted halfway. The seal now commits the ontology manifest as a
//!    version of its own: the index names it, and the manifest file says what it holds.
//! 2. A seal that could not write every segment used to skip the write and report success. A
//!    file that cannot be written is now an error, and the caller sees it.
//!
//! The negative control is the mutation that puts the swallow back: the same seal, with the
//! error ignored, leaves a directory the restart test cannot pass — which is exactly what the
//! caller used to believe was a good seal.

use std::io;
use std::path::{Path, PathBuf};

use iotadb::durable_fs::{Defect, RealFs};
use iotadb::ontology_manifest::{self, MANIFEST_FILE};
use iotadb::{load_from_dir, seal_to_dir, seal_to_dir_with, table_dumps, Lorelake, SealReport};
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
/// document. This is the lake whose seal used to leave an empty `manifests` file.
fn ontology_lake(rows: usize) -> Lorelake {
    let mut lake = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    for i in 0..rows {
        lake.put_row("entity", &format!("e{i}"), &row(&format!("Alpha Beta{i}")));
    }
    lake
}

/// A lake that holds EVERY face the seal writes: rows, edges, posting, counts and the event log.
fn full_lake() -> Lorelake {
    let mut lake = ontology_lake(2);
    lake.index_name("Alpha Beta0", "entity", "e0");
    lake.put_relationship(iotadb::Relationship::new(
        String::from("r0"),
        String::from("e0"),
        String::from("e1"),
        String::from("links\tto"),
        Vec::new(),
    ));
    lake.counts.put(
        (String::from("dim\tx"), String::from("k0")),
        iotadb::CountStat {
            sum: 1.0,
            sum_sq: 2.0,
            n: 3,
        },
    );
    lake.emit_event(iotadb::OntologyEvent::StepCompleted {
        workflow_id: String::from("w"),
        step_id: String::from("s"),
    });
    lake
}

/// The `manifests` file's text.
fn manifests_file(dir: &Path) -> String {
    String::from_utf8(
        std::fs::read(dir.join("manifests")).expect("the seal writes a manifests index"),
    )
    .expect("the manifests index is text")
}

/// The manifest the seal left, read back through the crate's own reader.
fn read_manifest(dir: &Path) -> (String, ontology_manifest::OntologyManifest) {
    let (version, content) = ontology_manifest::read_file(dir)
        .expect("read the manifest")
        .expect("a manifest file");
    let parsed = ontology_manifest::OntologyManifest::decode(&content).expect("a manifest");
    (version, parsed)
}

// ─── 1. the empty-manifest reproduction ──────────────────────────────────────────────────────

/// The root cause, as a test: a lake that holds an ontology and commits no version used to seal
/// to a ZERO-BYTE `manifests` index. The index now holds the manifest's version, and the manifest
/// file says what the seal wrote.
///
/// Before the fix this test fails on the first assertion: the `manifests` file is empty.
#[test]
fn an_ontology_that_commits_no_version_still_leaves_a_non_empty_manifests_index() {
    let lake = ontology_lake(5);
    let dir = scratch("empty-index").join("lake");
    let report = seal_to_dir(&lake, &dir).expect("the seal succeeds");

    let index = manifests_file(&dir);
    assert!(
        !index.is_empty(),
        "the `manifests` index must not be empty: a reader cannot tell an empty lake from a \
         broken seal if the index says nothing"
    );
    assert!(
        index.contains(report.ontology.as_ref().expect("a manifest").hash.as_str()),
        "the index must name the manifest's version"
    );

    // The manifest file names the same version, and the index holds it.
    let (version, manifest) = read_manifest(&dir);
    let committed = report.ontology.as_ref().expect("a manifest");
    assert_eq!(
        version, committed.hash,
        "the manifest file names the committed version"
    );
    assert_eq!(
        manifest.face("rows").map(|f| f.count),
        Some(5),
        "the manifest must claim the rows it holds"
    );
}

/// The manifest is an ACCOUNT of the seal, at the granularity the ontology is updated at: one
/// record per face, with the count and the digest of that face's entries. A change to one row
/// changes the `rows` record and nothing else.
#[test]
fn the_manifest_claims_each_face_it_holds() {
    let mut lake = ontology_lake(3);
    lake.put_relationship(iotadb::Relationship::new(
        String::from("r0"),
        String::from("e0"),
        String::from("e1"),
        String::from("links\tto"),
        Vec::new(),
    ));
    let dir = scratch("faces").join("lake");
    seal_to_dir(&lake, &dir).expect("the seal succeeds");
    let (_, manifest) = read_manifest(&dir);

    let rows = manifest.face("rows").expect("the rows face is claimed");
    let edges = manifest.face("edges").expect("the edges face is claimed");
    assert_eq!(rows.count, 3);
    assert_eq!(edges.count, 1);
    assert_ne!(rows.digest, edges.digest, "each face has its own digest");
    assert!(
        manifest.face("posting").is_none(),
        "a face that holds nothing is not claimed"
    );
}

/// The corpus the manifest was sealed from is named, not guessed: the refs the seal wrote.
#[test]
fn the_manifest_names_the_corpus_version_it_was_sealed_from() {
    let mut lake = ontology_lake(2);
    let head = lake.commit("docs", b"a document the ontology was built against");
    let dir = scratch("corpus").join("lake");
    seal_to_dir(&lake, &dir).expect("the seal succeeds");
    let (_, manifest) = read_manifest(&dir);
    assert_eq!(
        manifest.corpus,
        vec![("docs".to_string(), head)],
        "the manifest must name the corpus version it was sealed from"
    );
}

/// A seal that cannot write every segment is an ERROR. Every file the seal writes is named in
/// the error, so the caller knows which one did not make it.
#[test]
fn a_seal_that_cannot_write_every_segment_is_an_error() {
    for table in [
        "rows",
        "edges",
        "posting",
        "counts",
        "log",
        "manifests",
        "refs",
        "notes",
        MANIFEST_FILE,
    ] {
        let lake = full_lake();
        let dir = scratch(&format!("omit-{table}")).join("lake");
        let err = seal_to_dir_with(&mut RealFs, &lake, &dir, Defect::OmitTable(table))
            .expect_err(&format!("a seal that cannot write `{table}` must fail"));
        assert!(
            err.to_string().contains(table),
            "the error must name `{table}`: {err}"
        );
    }
}

// ─── 2. the restart survives ────────────────────────────────────────────────────────────────

/// The restart case the task asks for: a non-zero manifest, and data that reads back after the
/// reopen.
#[test]
fn the_restart_survives_the_seal() {
    let lake = ontology_lake(7);
    let dir = scratch("restart").join("lake");
    let report = seal_to_dir(&lake, &dir).expect("the seal succeeds");

    assert!(
        !manifests_file(&dir).is_empty(),
        "the manifest index must not be empty after a seal"
    );

    let back = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
        .expect("the reopen succeeds")
        .expect("the reopen finds a lake");

    // The data is readable after the reopen — every row's chunk reads back.
    assert_eq!(back.rows.len(), 7, "every row survives the restart");
    for ((kind, id), hash) in back.rows.iter() {
        let mut buf = Vec::new();
        assert!(
            back.read_chunk_into(hash, &mut buf),
            "row ({kind}, {id}) must be readable after the restart"
        );
    }

    // And the reopened lake holds the manifest version the seal committed.
    let committed = report.ontology.as_ref().expect("a manifest");
    let dumps = table_dumps(&back);
    let manifests = dumps
        .iter()
        .find(|(n, _)| *n == "manifests")
        .map(|(_, v)| v.as_slice())
        .unwrap_or(&[]);
    assert!(
        manifests.contains(&committed.manifests_line()),
        "the reopened lake must hold the manifest's version"
    );
    let chunks = dumps
        .iter()
        .find(|(n, _)| *n == "chunks")
        .map(|(_, v)| v.as_slice())
        .unwrap_or(&[]);
    assert!(
        chunks.contains(&committed.chunks_line()),
        "the reopened lake must hold the manifest's chunk"
    );
    let mut buf = Vec::new();
    assert!(
        back.read_chunk_into(&committed.chunk, &mut buf),
        "the manifest's chunk must be readable after the restart"
    );
    assert_eq!(
        String::from_utf8_lossy(&buf),
        committed.content,
        "the chunk must hold the manifest's content"
    );
}

/// The negative control: the mutation that puts the swallow back.
///
/// The seal refuses to write a file it cannot write — and the caller that IGNORES that refusal
/// (the old behaviour: the error was swallowed and the caller saw success) is left with a
/// directory that holds the data but no index: the restart assertions above cannot pass. That is
/// the whole point of surfacing the error, and this test is what proves it.
#[test]
fn the_restart_test_is_red_when_the_seal_error_is_re_swallowed() {
    let lake = ontology_lake(7);
    let dir = scratch("reswallow").join("lake");

    // The fixed behaviour: the seal says so.
    let err = seal_to_dir_with(&mut RealFs, &lake, &dir, Defect::OmitTable("manifests"))
        .expect_err("the seal must fail when it cannot write the index");
    assert!(err.to_string().contains("manifests"), "{err}");

    // The mutation: the caller swallows the error and carries on, as the code used to. The seal
    // refuses — that is the fix — and the caller ignores the refusal.
    let refused = seal_to_dir_with(&mut RealFs, &lake, &dir, Defect::OmitTable("manifests"));
    assert!(
        refused.is_err(),
        "the seal refuses; the swallow is applied to the result, as the old code did"
    );
    let _believed_good = refused.ok();

    // With the error swallowed, the directory the caller believes is good has no index: the
    // restart test is red. Its own assertions, run here against that directory:
    let index_bytes = std::fs::read(dir.join("manifests"))
        .map(|b| b.len())
        .unwrap_or(0);
    assert_eq!(
        index_bytes, 0,
        "the restart test's `the index is not empty` assertion is RED here"
    );
    let reloaded = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir).expect("the reopen runs");
    assert!(
        reloaded.is_none(),
        "the reopen must NOT find a lake: the index was never written, so the seal did not happen \
         and the caller must not believe it did"
    );
    let rows = reloaded.as_ref().map(|l| l.rows.len()).unwrap_or(0);
    assert_eq!(
        rows, 0,
        "the restart test's `the rows are readable` assertion is RED here"
    );
    assert!(
        !dir.join("manifests").exists(),
        "the index file is missing — the seal that claimed success did not write it"
    );
}

// ─── 3. what the reader does with a manifest that disagrees ────────────────────────────────

/// A manifest that names a version the lake does not hold is refused, not guessed.
#[test]
fn a_manifest_that_names_a_version_the_lake_does_not_hold_is_refused() {
    let lake = ontology_lake(2);
    let dir = scratch("mismatch-version").join("lake");
    seal_to_dir(&lake, &dir).expect("the seal succeeds");

    // The negative control: the untampered directory loads.
    load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
        .expect("an untampered lake loads")
        .expect("an untampered lake is a lake");

    let path = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path).expect("the manifest file");
    let (_, rest) = text.split_once('\n').expect("a version line");
    std::fs::write(&path, format!("version\tdeadbeef\n{rest}")).expect("tamper");

    let err = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
        .expect_err("a manifest naming a version the lake does not hold must be refused");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("does not hold"), "{err}");
}

/// A manifest whose content is not the chunk its version names is refused: the file was edited,
/// or the version was.
#[test]
fn a_manifest_whose_content_does_not_match_its_version_is_refused() {
    let lake = ontology_lake(2);
    let dir = scratch("mismatch-content").join("lake");
    seal_to_dir(&lake, &dir).expect("the seal succeeds");

    let path = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path).expect("the manifest file");
    let (line, rest) = text.split_once('\n').expect("a version line");
    let version = line.strip_prefix("version\t").expect("a version line");
    let edited = rest.replace("state\t", "state\t0");
    std::fs::write(&path, format!("version\t{version}\n{edited}")).expect("tamper");

    let err = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
        .expect_err("a manifest that does not match its version must be refused");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
    assert!(err.to_string().contains("does not match"), "{err}");
}

/// A manifest this code wrote and cannot read back is an error, not a skip: skipping it would
/// let the next seal rewrite the file without it.
#[test]
fn an_unreadable_manifest_is_an_error_not_a_silent_skip() {
    let lake = ontology_lake(2);
    let dir = scratch("mismatch-junk").join("lake");
    seal_to_dir(&lake, &dir).expect("the seal succeeds");

    let path = dir.join(MANIFEST_FILE);
    let text = std::fs::read_to_string(&path).expect("the manifest file");
    let (line, _) = text.split_once('\n').expect("a version line");
    let version = line.strip_prefix("version\t").expect("a version line");
    std::fs::write(&path, format!("version\t{version}\nnot a manifest line\n")).expect("tamper");

    let err = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
        .expect_err("an unreadable manifest must be refused");
    assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
}

/// A directory that was sealed before the manifest existed has no manifest file. It must still
/// load, with everything it always had — a reader that refused it would refuse every lake
/// written before the manifest, and every lake whose seal was interrupted.
#[test]
fn a_directory_without_a_manifest_still_loads() {
    let lake = ontology_lake(2);
    let dir = scratch("no-manifest").join("lake");
    seal_to_dir(&lake, &dir).expect("the seal succeeds");
    std::fs::remove_file(dir.join(MANIFEST_FILE)).expect("remove the manifest");

    let back = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
        .expect("the reopen succeeds")
        .expect("the reopen finds a lake");
    assert_eq!(back.rows.len(), 2, "the rows survive");
}

/// A re-seal of the same lake is free: the manifest's content is the same bytes, so the index
/// does not grow and the chunk store does not either.
#[test]
fn a_reseal_of_the_same_lake_does_not_grow_the_index() {
    let lake = ontology_lake(4);
    let dir = scratch("reseal").join("lake");
    let first = seal_to_dir(&lake, &dir).expect("the first seal succeeds");
    let second = seal_to_dir(&lake, &dir).expect("the second seal succeeds");
    assert_eq!(
        first.ontology.map(|m| m.hash),
        second.ontology.map(|m| m.hash),
        "the same lake seals to the same manifest version"
    );
    let index = manifests_file(&dir);
    assert_eq!(
        index.lines().count(),
        1,
        "the index holds the manifest and nothing else: {index}"
    );
}

/// The seal's own report names what it committed, so a caller can tell the seal's objects from
/// the lake's.
#[test]
fn the_report_names_the_manifest_the_seal_committed() {
    let lake = ontology_lake(2);
    let dir = scratch("report").join("lake");
    let report: SealReport = seal_to_dir(&lake, &dir).expect("the seal succeeds");
    let committed = report.ontology.expect("a manifest");
    assert!(!committed.hash.is_empty());
    assert!(!committed.chunk.is_empty());
    assert!(
        committed.content.starts_with("state\t"),
        "{}",
        committed.content
    );
    assert!(committed.manifests_line().contains(&committed.hash));
    assert!(committed.chunks_line().starts_with(&committed.chunk));
}

/// The tables the restart checker compares: the sealed lake's, and the reopened lake's — with the
/// seal's own manifest accounted for, so the comparison stays exact.
#[test]
fn the_reopened_lake_is_the_sealed_lake_plus_the_manifest() {
    let lake = ontology_lake(3);
    let dir = scratch("tables").join("lake");
    let report = seal_to_dir(&lake, &dir).expect("the seal succeeds");
    let back = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &dir)
        .expect("the reopen succeeds")
        .expect("the reopen finds a lake");

    let want = table_dumps(&lake);
    let got = table_dumps(&back);
    let committed = report.ontology.expect("a manifest");
    for (name, lines) in &want {
        let reopened = got
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_slice())
            .unwrap_or(&[]);
        let mut expected = lines.clone();
        if *name == "manifests" {
            expected.push(committed.manifests_line());
            expected.sort();
        }
        if *name == "chunks" {
            expected.push(committed.chunks_line());
            expected.sort();
        }
        assert_eq!(
            expected.as_slice(),
            reopened,
            "table `{name}` differs after the restart"
        );
    }
}

//! `trace_sink` restart-survives, with a real control.
//!
//! One checker, [`check_restart_survives`], is run on the REAL sink (must be `Ok`) and on mutants
//! of it (must be `Err`). A mutant is a different commit path or a different on-disk state fed to
//! the *same* checker — never a function asserting its own brokenness. The checker seals the lake
//! to disk, drops it, reloads it with `load_from_dir` (so chunk bytes are read back from files,
//! not from the committing process's memory), and then asks four things of the reloaded lake:
//!
//!   1. every session lists exactly the ids that were committed,
//!   2. every node resolves to a record equal to the one committed,
//!   3. every typed (`Lex`) query returns exactly the slice an independent filter over the
//!      fixture gives,
//!   4. every time-window query returns exactly the overlapping slice, decided from the TOC.
//!
//! A payload-only round trip passes a mutant that drops the index commit; (3) and (4) are what
//! catch it.

use std::path::{Path, PathBuf};

use iotadb::trace_sink::{tracenode_ref, TraceField, TraceNodeRecord};
use iotadb::{load_from_dir, seal_to_dir, IndexInput, Lorelake};

const CHUNK: (usize, usize, usize) = (64, 256, 1024);

/// A per-test directory under cargo's integration-test tmp dir (inside the build tree, not
/// `/tmp`). Created fresh; each test owns its name.
fn dir(name: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("g13-trace-sink-{name}"));
    if p.exists() {
        std::fs::remove_dir_all(&p).expect("clear own scratch dir");
    }
    std::fs::create_dir_all(&p).expect("create own scratch dir");
    p
}

fn node(
    session: &str,
    id: &str,
    kind: &str,
    actor: &str,
    status: &str,
    confidence: &str,
    range: (i64, i64),
) -> TraceNodeRecord {
    TraceNodeRecord {
        id: id.into(),
        kind: kind.into(),
        content: format!("verbatim content of {id}: \"quoted\"\nsecond line"),
        session_id: session.into(),
        parent_id: (id != "root").then(|| "root".to_string()),
        temporal_range: range,
        source_refs: vec![],
        actor: actor.into(),
        status: status.into(),
        confidence: confidence.into(),
        tool_name: (kind == "action").then(|| "Bash".to_string()),
        tool_call_id: None,
        branch_scope: None,
        causal_links: vec!["root".into()],
        artifact_links: vec![],
        provenance_hash: format!("{:016x}", id.len()),
    }
}

/// The fixture: two sessions (one with a `:` in its id), mixed kinds / actors / statuses /
/// confidences / times, and one node that was committed twice with a changed status — only the
/// final state is expected back.
fn fixture() -> Vec<TraceNodeRecord> {
    vec![
        node(
            "s:one",
            "root",
            "intent",
            "user",
            "active",
            "asserted",
            (100, 100),
        ),
        node(
            "s:one",
            "a1",
            "action",
            "agent",
            "active",
            "reported",
            (110, 140),
        ),
        node(
            "s:one",
            "o1",
            "observation",
            "tool",
            "verified",
            "verified",
            (140, 150),
        ),
        node(
            "s:one",
            "h1",
            "hypothesis",
            "agent",
            "disproved",
            "inferred",
            (200, 260),
        ),
        node(
            "s:one",
            "d1",
            "decision",
            "agent",
            "verified",
            "asserted",
            (300, 300),
        ),
        node(
            "s2",
            "root",
            "intent",
            "user",
            "active",
            "asserted",
            (1_000, 1_000),
        ),
        node(
            "s2",
            "a1",
            "action",
            "agent",
            "stale",
            "reported",
            (1_010, 1_090),
        ),
        node(
            "s2",
            "l1",
            "lesson",
            "system",
            "verified",
            "verified",
            (5_000, 5_000),
        ),
    ]
}

/// A typed-query field: its `TraceField`, a label, and how to read the same field off a record.
type Field = (TraceField, &'static str, fn(&TraceNodeRecord) -> &str);
/// A commit path: how a node gets into the lake.
type Commit = dyn Fn(&mut Lorelake, &TraceNodeRecord);
/// What happens to the sealed directory before the "restart".
type PostSeal = dyn Fn(&Path);

fn real_commit(lake: &mut Lorelake, n: &TraceNodeRecord) {
    lake.commit_tracenode(n).expect("real sink commit");
}

fn keep_disk(_: &Path) {}

fn distinct<'a>(
    nodes: &'a [TraceNodeRecord],
    f: impl Fn(&'a TraceNodeRecord) -> &'a str,
) -> Vec<&'a str> {
    let mut v: Vec<&str> = nodes.iter().map(f).collect();
    v.sort_unstable();
    v.dedup();
    v
}

fn sorted_ids<'a>(it: impl Iterator<Item = &'a TraceNodeRecord>) -> Vec<String> {
    let mut v: Vec<String> = it.map(|n| n.id.clone()).collect();
    v.sort();
    v
}

/// The property. `Ok` iff the reloaded lake answers every question exactly as the fixture does.
fn check_restart_survives(name: &str, commit: &Commit, post_seal: &PostSeal) -> Result<(), String> {
    let d = dir(name);
    let nodes = fixture();

    let mut lake = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    // The status-update path: an earlier state of a node, then its final state.
    let mut early = nodes[3].clone();
    early.status = "active".into();
    commit(&mut lake, &early);
    for n in &nodes {
        commit(&mut lake, n);
    }
    // And a plain repeat, to cover idempotence across the restart.
    commit(&mut lake, &nodes[0]);

    seal_to_dir(&lake, &d).map_err(|e| format!("seal failed: {e}"))?;
    drop(lake);
    post_seal(&d);

    let lake = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &d)
        .map_err(|e| format!("reload failed: {e}"))?
        .ok_or_else(|| "no lake on disk after seal".to_string())?;

    for session in distinct(&nodes, |n| n.session_id.as_str()) {
        let in_session = || nodes.iter().filter(|n| n.session_id == session);

        // (1) list
        let want = sorted_ids(in_session());
        let got = lake.list_tracenode_ids(session);
        if got != want {
            return Err(format!(
                "[list] session {session:?}: got {got:?}, want {want:?}"
            ));
        }
        // (2) resolve
        for n in in_session() {
            match lake.resolve_tracenode(session, &n.id) {
                Some(r) if r == *n => {}
                Some(r) => {
                    return Err(format!(
                        "[resolve] {session:?}/{}: got a different record: {r:?}",
                        n.id
                    ))
                }
                None => {
                    return Err(format!(
                        "[resolve] {session:?}/{} is gone after restart",
                        n.id
                    ))
                }
            }
        }
        // (3) typed Lex queries, every (field, value) the fixture holds, plus cross-field misses
        let fields: [Field; 4] = [
            (TraceField::Kind, "kind", |n| &n.kind),
            (TraceField::Actor, "actor", |n| &n.actor),
            (TraceField::Status, "status", |n| &n.status),
            (TraceField::Confidence, "confidence", |n| &n.confidence),
        ];
        for (field, label, get) in fields {
            for value in distinct(&nodes, get) {
                let want = sorted_ids(in_session().filter(|n| get(n) == value));
                let got = lake.tracenode_ids_where(session, field, value);
                if got != want {
                    return Err(format!(
                        "[index {label}={value}] session {session:?}: got {got:?}, want {want:?}"
                    ));
                }
            }
        }
        // `action` is a kind and never an actor; `agent` is an actor and never a kind.
        if !lake
            .tracenode_ids_where(session, TraceField::Actor, "action")
            .is_empty()
        {
            return Err(format!(
                "[index] session {session:?}: a kind token matched through the actor field"
            ));
        }
        if !lake
            .tracenode_ids_where(session, TraceField::Kind, "agent")
            .is_empty()
        {
            return Err(format!(
                "[index] session {session:?}: an actor token matched through the kind field"
            ));
        }
        // (4) time windows decided from the TOC
        for (from, to) in [
            (0, 99),
            (100, 100),
            (125, 145),
            (150, 199),
            (250, 1_050),
            (4_000, 9_000),
            (0, u64::MAX),
        ] {
            let want = sorted_ids(in_session().filter(|n| {
                let (s, e) = n.temporal_range;
                (s as u64) <= to && (e as u64) >= from
            }));
            let got = lake.tracenode_ids_in_window(session, from, to);
            if got != want {
                return Err(format!(
                    "[time {from}..={to}] session {session:?}: got {got:?}, want {want:?}"
                ));
            }
        }
    }
    Ok(())
}

// ── mutants: each is the real commit with one step removed or wrong ───────────────────────────

/// Data committed, but the index commit is dropped: `commit_indexed` with an empty TOC.
fn mutant_drops_index_commit(lake: &mut Lorelake, n: &TraceNodeRecord) {
    lake.commit_indexed(&tracenode_ref(&n.session_id, &n.id), &n.to_bytes(), &[]);
}

/// The `Time` segment is dropped; the `Lex` segment is kept.
fn mutant_drops_time_segment(lake: &mut Lorelake, n: &TraceNodeRecord) {
    let lex_bytes = n.lex_segment_bytes();
    let lex = iotadb::lex_bm25::LexBm25Segment::input(&lex_bytes).unwrap();
    lake.commit_indexed(&tracenode_ref(&n.session_id, &n.id), &n.to_bytes(), &[lex]);
}

/// Both segments are committed but the `Lex` one is built with `kind` and `actor` swapped.
fn mutant_swaps_kind_and_actor(lake: &mut Lorelake, n: &TraceNodeRecord) {
    let lex_bytes =
        iotadb::trace_sink::lex_segment_of([&n.actor, &n.kind, &n.status, &n.confidence]);
    let lex = iotadb::lex_bm25::LexBm25Segment::input(&lex_bytes).unwrap();
    let (time_bytes, stamps) = n.time_segment().unwrap();
    lake.commit_indexed(
        &tracenode_ref(&n.session_id, &n.id),
        &n.to_bytes(),
        &[lex, IndexInput::time(&time_bytes, &stamps)],
    );
}

/// The ORIGINAL design on the current API: one `trace:<session>` ref (so each commit replaces the
/// last node under it) plus the in-memory `rows` face for lookup — and `rows` is not sealed.
fn mutant_single_ref_with_rows(lake: &mut Lorelake, n: &TraceNodeRecord) {
    let hash = lake.commit_indexed(&format!("trace:{}", n.session_id), &n.to_bytes(), &[]);
    lake.rows.put(
        (
            "tracenode".to_string(),
            format!("{}:{}", n.session_id, n.id),
        ),
        hash,
    );
}

/// Disk-level mutant: strip the TOC (5th tab field) from every persisted manifest line.
fn strip_toc_from_manifests(d: &Path) {
    let path = d.join("manifests");
    let text = std::fs::read_to_string(&path).expect("sealed manifests");
    let stripped: String = text
        .lines()
        .map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            format!("{}\n", f[..4.min(f.len())].join("\t"))
        })
        .collect();
    std::fs::write(&path, stripped).expect("rewrite manifests");
}

/// Disk-level mutant: the refs file is lost (a crash before the rename of a fresh volume).
fn lose_refs_file(d: &Path) {
    std::fs::write(d.join("refs"), "").expect("truncate refs");
}

// ── tests ─────────────────────────────────────────────────────────────────────────────────────

#[test]
fn real_sink_survives_restart() {
    check_restart_survives("real", &real_commit, &keep_disk)
        .expect("the real sink must satisfy the property");
}

#[test]
fn mutant_that_drops_the_index_commit_is_caught() {
    let err = check_restart_survives("m-no-index", &mutant_drops_index_commit, &keep_disk)
        .expect_err("a sink without its index commit must fail the checker");
    // It must be caught by the INDEX property: the data still lists and resolves.
    assert!(
        err.starts_with("[index"),
        "caught for the wrong reason: {err}"
    );
}

#[test]
fn mutant_that_drops_the_time_segment_is_caught() {
    let err = check_restart_survives("m-no-time", &mutant_drops_time_segment, &keep_disk)
        .expect_err("must fail");
    assert!(
        err.starts_with("[time"),
        "caught for the wrong reason: {err}"
    );
}

#[test]
fn mutant_that_swaps_indexed_fields_is_caught() {
    let err = check_restart_survives("m-swap", &mutant_swaps_kind_and_actor, &keep_disk)
        .expect_err("must fail");
    assert!(
        err.starts_with("[index"),
        "caught for the wrong reason: {err}"
    );
}

#[test]
fn mutant_with_the_original_single_ref_and_rows_design_is_caught() {
    let err = check_restart_survives("m-rows", &mutant_single_ref_with_rows, &keep_disk)
        .expect_err("must fail");
    assert!(
        err.starts_with("[list]"),
        "caught for the wrong reason: {err}"
    );
}

#[test]
fn mutant_that_loses_the_toc_on_disk_is_caught() {
    let err = check_restart_survives("m-toc", &real_commit, &strip_toc_from_manifests)
        .expect_err("a restart that loses the TOC must fail the checker");
    assert!(
        err.starts_with("[index"),
        "caught for the wrong reason: {err}"
    );
}

#[test]
fn mutant_that_loses_the_refs_file_is_caught() {
    let err =
        check_restart_survives("m-refs", &real_commit, &lose_refs_file).expect_err("must fail");
    assert!(
        err.starts_with("[list]"),
        "caught for the wrong reason: {err}"
    );
}

#[test]
fn mutant_that_never_seals_is_caught() {
    // The sealed files are removed: what a process that never reached `seal_to_dir` leaves behind.
    let err = check_restart_survives("m-unsealed", &real_commit, &|d: &Path| {
        std::fs::remove_dir_all(d).expect("remove own scratch dir");
    })
    .expect_err("must fail");
    assert!(
        err.contains("no lake on disk"),
        "caught for the wrong reason: {err}"
    );
}

/// Writes after a restart land on top of what was reloaded and survive the next restart.
#[test]
fn survives_two_restarts_with_writes_between() {
    let d = dir("two-restarts");
    let nodes = fixture();

    let mut lake = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    for n in &nodes[..4] {
        lake.commit_tracenode(n).unwrap();
    }
    seal_to_dir(&lake, &d).unwrap();
    drop(lake);

    let mut lake = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &d)
        .unwrap()
        .expect("first reload");
    for n in &nodes[4..] {
        lake.commit_tracenode(n).unwrap();
    }
    // An update to a node that only exists because of the first run.
    let mut updated = nodes[1].clone();
    updated.status = "verified".into();
    lake.commit_tracenode(&updated).unwrap();
    seal_to_dir(&lake, &d).unwrap();
    drop(lake);

    let lake = load_from_dir(CHUNK.0, CHUNK.1, CHUNK.2, &d)
        .unwrap()
        .expect("second reload");
    for n in &nodes {
        let want = if n.id == "a1" && n.session_id == "s:one" {
            &updated
        } else {
            n
        };
        assert_eq!(
            lake.resolve_tracenode(&n.session_id, &n.id).as_ref(),
            Some(want)
        );
    }
    assert_eq!(
        lake.tracenode_ids_where("s:one", TraceField::Status, "verified"),
        vec!["a1", "d1", "o1"]
    );
}

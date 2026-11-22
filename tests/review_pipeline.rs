//! The review layer through its **public** API, from outside the crate.
//!
//! The full scenario — the round trip, the tamper detector, the lost-tail detector, the
//! fail-closed gate — lives in the library's own test module (`src/review/pipeline_tests.rs`),
//! because the CI workflow runs `cargo test --workspace --lib` and a scenario under `tests/`
//! would not run there at all.
//!
//! What this file earns its place for is the *outside* view: that the paths a consumer uses
//! (`iotadb::review::…`) are public, and that the pipeline works when it is driven from
//! another crate.

use iotadb::review::citation::{
    self, GateError, ReferenceResolver, ResolveError, VerifiedReference,
};
use iotadb::review::flow;
use iotadb::review::log::{self, ChainStatus};
use iotadb::review::schema::{ChecklistItem, Protocol, Report, ReportStatus, Source, Study};
use iotadb::review::ReviewStore;
use iotadb::Lorelake;

/// The lake's chunk geometry.
const CHUNK: (usize, usize, usize) = (64, 256, 1024);

/// A review with one report, one study and a complete checklist.
fn a_review() -> ReviewStore {
    let mut store = ReviewStore::new();
    store
        .register_protocol(Protocol::new("demo", "Does folding help?", "2024-06-30"))
        .unwrap();
    store.lock(1).unwrap();
    store
        .add_report(Report {
            id: "r1".into(),
            source: Source::Database,
            title: "one".into(),
            doi: Some("10.1000/one".into()),
            status: ReportStatus::Included,
            at_ms: 2,
        })
        .unwrap();
    store
        .add_study(Study {
            id: "s1".into(),
            title: "study".into(),
            report_ids: vec!["r1".into()],
            included: true,
            exclusion: None,
        })
        .unwrap();
    for template in &iotadb::review::schema::PRISMA_2020 {
        store
            .set_checklist_item(ChecklistItem {
                id: template.id,
                subitems: template.subitems.iter().map(|s| (*s).to_string()).collect(),
                title: template.title.to_string(),
                evidence: vec!["study:s1".into()],
            })
            .unwrap();
    }
    store
}

#[test]
fn the_public_api_carries_a_review_from_the_records_to_the_report() {
    let store = a_review();
    let dir = tempfile::tempdir().unwrap();
    let mut lake = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    store.commit(&mut lake, "reviews/demo").unwrap();
    log::seal(&lake, dir.path()).unwrap();

    let lake = log::load_with(dir.path(), CHUNK).unwrap().expect("a lake");
    let (records, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    assert!(status.is_verified(), "{status:?}");

    let reloaded = ReviewStore::replay(records);
    let report = flow::render_report(&reloaded).expect("the report renders");
    assert!(report.contains("Records identified: **1**"), "{report}");
    assert!(
        report.contains("Checklist satisfied: 27/27 items."),
        "{report}"
    );
}

#[test]
fn the_public_gate_refuses_an_unverifiable_reference() {
    let mut store = a_review();
    store
        .add_reference(iotadb::review::schema::Reference {
            key: "smith2020".into(),
            doi: "10.1000/one".into(),
            title: "one".into(),
            year: 2020,
            evidence: vec!["study:s1".into()],
        })
        .unwrap();
    let protocol = store.active_protocol().cloned().unwrap();

    struct KnowsNothing;
    impl ReferenceResolver for KnowsNothing {
        fn resolve(&self, _doi: &str) -> Result<VerifiedReference, ResolveError> {
            Err(ResolveError::NotFound)
        }
    }

    let error = citation::gate(
        &store,
        &KnowsNothing,
        &citation::UnknownRetractions,
        &protocol,
    )
    .unwrap_err();
    assert!(
        matches!(error, GateError::Rejected { .. }),
        "the gate refused: {error}"
    );
}

#[test]
fn the_public_chain_reports_a_tampered_lake() {
    let store = a_review();
    let mut lake = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    store.commit(&mut lake, "reviews/demo").unwrap();

    let (records, _) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    let mut tampered = records.clone();
    let report = tampered
        .iter_mut()
        .find_map(|r| match &mut r.record {
            iotadb::review::schema::RecordKind::Report(report) => Some(report),
            _ => None,
        })
        .expect("the log holds a report");
    report.title = "rewritten".into();
    let encoded = log::encode(&tampered).unwrap();
    lake.commit_indexed("reviews/demo", &encoded.bytes, &[]);

    let (_, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    assert!(matches!(status, ChainStatus::Diverged { .. }), "{status:?}");
}

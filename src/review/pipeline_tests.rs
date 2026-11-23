//! The review pipeline, end to end: records → lake → seal → load → report.
//!
//! This is the property the whole layer exists for: **the report is a regenerable artifact**.
//! A review is written into an iotadb lake, sealed to disk, read back, and rendered — and the
//! rendered report is computed from the records that came back, not from anything the test
//! kept in memory.
//!
//! The negative control is here too: a lake whose records were rewritten after the checkpoint
//! was taken is **refused**, not rendered. A pipeline that renders from a tampered lake is
//! worse than no pipeline, because it produces a plausible report over evidence that no
//! longer says what it said.
//!
//! It lives in the library's test module rather than in `tests/` on purpose: the CI workflow
//! runs `cargo test --workspace --lib`, so a scenario that only CI cannot run is a scenario
//! that does not run at all.

#![cfg(test)]

use std::path::Path;

use crate::review::citation::{
    self, GateError, ReferenceResolver, ResolveError, VerifiedReference,
};
use crate::review::flow;
use crate::review::log::{self, ChainStatus};
use crate::review::schema::{
    ArbiterResolution, Certainty, ChecklistItem, Decision, ExclusionReason, Protocol, Report,
    ReportStatus, Rob2Assessment, Rob2Domain, Rob2Judgement, ScreeningDecision, Source, Study,
};
use crate::review::writeup;
use crate::review::ReviewStore;
use crate::Lorelake;

/// The lake's chunk geometry.
const CHUNK: (usize, usize, usize) = (64, 256, 1024);

/// A review with everything a report needs.
fn a_review() -> ReviewStore {
    let mut store = ReviewStore::new();
    let mut protocol = Protocol::new(
        "demo",
        "Does folding improve retrieval latency?",
        "2024-06-30",
    );
    protocol.search_strings = vec!["(fold AND retrieval)".into()];
    protocol.analysis_plan = "Random-effects meta-analysis of the reported latency delta.".into();
    store.register_protocol(protocol).unwrap();
    store.lock(1_700_000_000_000).unwrap();

    // Three reports: one excluded as a duplicate before screening, one excluded at screening,
    // one included.
    store
        .add_report(Report {
            id: "r1".into(),
            source: Source::Database,
            title: "A duplicate record".into(),
            doi: Some("10.1000/dup".into()),
            status: ReportStatus::Excluded {
                at: crate::review::schema::Stage::Identification,
                reason: ExclusionReason::Duplicate,
            },
            at_ms: 1_700_000_001_000,
        })
        .unwrap();
    store
        .add_report(Report {
            id: "r2".into(),
            source: Source::Database,
            title: "Wrong design".into(),
            doi: Some("10.1000/wrong-design".into()),
            status: ReportStatus::Excluded {
                at: crate::review::schema::Stage::Screening,
                reason: ExclusionReason::WrongDesign,
            },
            at_ms: 1_700_000_002_000,
        })
        .unwrap();
    store
        .add_report(Report {
            id: "r3".into(),
            source: Source::Database,
            title: "The included study".into(),
            doi: Some("10.1000/included".into()),
            status: ReportStatus::Included,
            at_ms: 1_700_000_003_000,
        })
        .unwrap();
    store
        .add_study(Study {
            id: "s1".into(),
            title: "The included study".into(),
            report_ids: vec!["r3".into()],
            included: true,
            exclusion: None,
        })
        .unwrap();

    // Two blinded screeners on r3, agreeing.
    for reviewer in ["reviewer-a", "reviewer-b"] {
        store
            .record_decision(ScreeningDecision {
                report_id: "r3".into(),
                reviewer: reviewer.into(),
                round: 1,
                blinded: true,
                decision: Decision::Include,
                reason: None,
                at_ms: 1_700_000_004_000,
            })
            .unwrap();
    }
    // The two disagree on r2, and the arbiter settles it.
    store
        .record_decision(ScreeningDecision {
            report_id: "r2".into(),
            reviewer: "reviewer-a".into(),
            round: 1,
            blinded: true,
            decision: Decision::Include,
            reason: None,
            at_ms: 1_700_000_005_000,
        })
        .unwrap();
    store
        .record_decision(ScreeningDecision {
            report_id: "r2".into(),
            reviewer: "reviewer-b".into(),
            round: 1,
            blinded: true,
            decision: Decision::Exclude,
            reason: Some(ExclusionReason::WrongDesign),
            at_ms: 1_700_000_005_500,
        })
        .unwrap();
    store
        .resolve(ArbiterResolution {
            report_id: "r2".into(),
            round: 1,
            arbiter: "reviewer-c".into(),
            decision: Decision::Exclude,
            at_ms: 1_700_000_006_000,
        })
        .unwrap();

    // The appraisal: one included study with a high risk of bias on one outcome.
    store
        .add_appraisal(Rob2Assessment {
            study_id: "s1".into(),
            outcome: "latency".into(),
            domains: vec![
                Rob2Domain {
                    id: "D1".into(),
                    judgement: Rob2Judgement::Low,
                    note: "randomised".into(),
                },
                Rob2Domain {
                    id: "D2".into(),
                    judgement: Rob2Judgement::Low,
                    note: String::new(),
                },
                Rob2Domain {
                    id: "D3".into(),
                    judgement: Rob2Judgement::High,
                    note: "attrition".into(),
                },
                Rob2Domain {
                    id: "D4".into(),
                    judgement: Rob2Judgement::Low,
                    note: String::new(),
                },
                Rob2Domain {
                    id: "D5".into(),
                    judgement: Rob2Judgement::Low,
                    note: String::new(),
                },
            ],
        })
        .unwrap();

    // One reference, with the evidence behind it.
    store
        .add_reference(crate::review::schema::Reference {
            key: "smith2020".into(),
            doi: "10.1000/included".into(),
            title: "The included study".into(),
            year: 2020,
            evidence: vec!["study:s1".into()],
        })
        .unwrap();

    // Every checklist item, with evidence that resolves.
    for template in &crate::review::schema::PRISMA_2020 {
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

/// Commit the review to a lake and seal it to a directory.
fn seal_review(store: &ReviewStore, dir: &Path) -> Lorelake {
    let mut lake = Lorelake::new(CHUNK.0, CHUNK.1, CHUNK.2);
    store.commit(&mut lake, "reviews/demo").unwrap();
    log::seal(&lake, dir).unwrap();
    lake
}

#[test]
fn a_review_survives_the_round_trip_and_the_report_is_regenerated_from_it() {
    let store = a_review();
    let dir = tempfile::tempdir().unwrap();
    seal_review(&store, dir.path());

    // Read it back from disk — not from the store the test built.
    let lake = log::load_with(dir.path(), CHUNK)
        .unwrap()
        .expect("a lake on disk");
    let (records, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    assert!(status.is_verified(), "the chain must verify: {status:?}");

    let reloaded = ReviewStore::replay(records);
    let report = flow::render_report(&reloaded).expect("the report renders");

    // The counts in the report are the counts in the records.
    assert!(report.contains("Records identified: **3**"), "{report}");
    assert!(report.contains("Records screened: **2**"), "{report}");
    assert!(
        report.contains("Studies included in the synthesis: **1**"),
        "{report}"
    );
    assert!(
        report.contains("duplicate: 1"),
        "the exclusion reason is counted: {report}"
    );
    assert!(
        report.contains("wrong_design: 1"),
        "the exclusion reason is counted: {report}"
    );
    assert!(
        report.contains("Checklist satisfied: 27/27 items."),
        "{report}"
    );
    // The screening audit's kappa and the GRADE certainty are in there too.
    assert!(report.contains("Cohen's"), "{report}");
    assert!(
        report.contains("low"),
        "the high risk of bias downgrades the certainty: {report}"
    );
}

#[test]
fn a_lake_whose_records_were_rewritten_is_refused() {
    let store = a_review();
    let dir = tempfile::tempdir().unwrap();
    let mut lake = seal_review(&store, dir.path());

    // Rewrite one record's title and commit the rewritten bytes under the same ref.
    let (records, _) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    let mut tampered = records.clone();
    let report = tampered
        .iter_mut()
        .find_map(|r| match &mut r.record {
            crate::review::schema::RecordKind::Report(report) => Some(report),
            _ => None,
        })
        .expect("the log holds a report");
    report.title = "a title nobody wrote".into();
    let encoded = log::encode(&tampered).unwrap();
    lake.commit_indexed("reviews/demo", &encoded.bytes, &[]);

    let (_, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    assert!(
        matches!(status, ChainStatus::Diverged { .. }),
        "the chain must diverge: {status:?}"
    );
    assert!(
        status.require_verified("reviews/demo").is_err(),
        "and the reader must refuse it"
    );
}

#[test]
fn a_lake_whose_tail_was_lost_is_refused() {
    let store = a_review();
    let dir = tempfile::tempdir().unwrap();
    let mut lake = seal_review(&store, dir.path());

    let (records, _) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    let truncated = log::encode(&records[..records.len() - 1]).unwrap();
    lake.commit_indexed("reviews/demo", &truncated.bytes, &[]);

    let (_, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    assert!(
        matches!(status, ChainStatus::LostTail { .. }),
        "the chain must report the lost tail: {status:?}"
    );
}

#[test]
fn the_write_up_renders_a_figure_the_critic_accepts() {
    let store = a_review();
    let dir = tempfile::tempdir().unwrap();
    seal_review(&store, dir.path());
    let lake = log::load_with(dir.path(), CHUNK).unwrap().unwrap();
    let (records, _) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    let reloaded = ReviewStore::replay(records);

    let report = writeup::compose(&reloaded, &writeup::LocalCritic).expect("the write-up renders");
    assert!(report.contains("prisma-flow.png"), "{report}");
    assert!(report.contains("Critic: accepted the figure"), "{report}");
}

#[test]
fn the_write_up_compiles_to_a_pdf_that_a_reader_can_open() {
    let store = a_review();
    let dir = tempfile::tempdir().unwrap();
    seal_review(&store, dir.path());
    let lake = log::load_with(dir.path(), CHUNK).unwrap().unwrap();
    let (records, _) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    let reloaded = ReviewStore::replay(records);

    let pdf = writeup::compose_pdf(&reloaded, &writeup::LocalCritic).expect("the PDF compiles");
    assert!(pdf.starts_with(b"%PDF-1.7"));
    assert!(pdf.ends_with(b"%%EOF\n"));
    let text = String::from_utf8_lossy(&pdf);
    assert!(text.contains("/Type /Catalog"));
    assert!(text.contains("/Type /Pages"));
    assert!(text.contains("/Subtype /Image"), "the figure is embedded");
    // The report's own numbers are in the PDF.
    assert!(text.contains("Records identified: 3"));
    assert!(text.contains("Studies included in the synthesis: 1"));
}

#[test]
fn a_rejected_figure_stops_the_pdf_as_well_as_the_report() {
    struct Reject;
    impl writeup::FigureCritic for Reject {
        fn inspect(
            &self,
            figure: &writeup::RenderedFigure,
        ) -> Result<writeup::Critique, writeup::CritiqueError> {
            Ok(writeup::Critique {
                figure: figure.spec.id.clone(),
                rejected: true,
                reason: "the bars do not match the data".into(),
            })
        }
    }
    let store = a_review();
    let error = writeup::compose_pdf(&store, &Reject).unwrap_err();
    assert!(
        matches!(&error, writeup::WriteupError::FigureRejected { figure, .. } if figure == "prisma-flow"),
        "error was {error:?}"
    );
}

#[test]
fn a_decision_run_and_its_typed_answers_survive_the_round_trip() {
    use crate::review::decision::{parse_answer, DecisionRun};

    let mut store = a_review();
    let run = DecisionRun {
        id: "run-1".into(),
        endpoint: "http://127.0.0.1:8000".into(),
        model: "peregrine-ng-fold-decider-v1".into(),
        suite: "apolinario/decision-index 0.2.1".into(),
        started_at_ms: 1_700_000_000_000,
    };
    store.add_decision_run(run.clone()).unwrap();

    const CHOICE: &str = r#"{"type":"choice","choice":"a","probabilities":{"a":0.75,"b":0.25}}"#;
    const NOUL: &str = r#"{"type":"noul","noul":0.513}"#;
    let choice = parse_answer("run-1", "q1", CHOICE).unwrap();
    let noul = parse_answer("run-1", "q2", NOUL).unwrap();
    store.add_typed_decision(choice.clone()).unwrap();
    store.add_typed_decision(noul.clone()).unwrap();

    let dir = tempfile::tempdir().unwrap();
    seal_review(&store, dir.path());
    let lake = log::load_with(dir.path(), CHUNK).unwrap().expect("a lake");
    let (records, status) = ReviewStore::read(&lake, "reviews/demo").unwrap();
    assert!(status.is_verified(), "{status:?}");

    let reloaded = ReviewStore::replay(records);
    assert_eq!(reloaded.decision_runs.len(), 1);
    assert_eq!(reloaded.typed_decisions.len(), 2);
    let stored = reloaded
        .typed_decisions
        .get(&"run-1:q1".to_string())
        .expect("the choice answer is in the record");
    assert_eq!(stored.raw, CHOICE, "the answer is kept verbatim");
    assert_eq!(stored.choice.as_deref(), Some("a"));
    assert_eq!(stored.probability_of("b"), Some(0.25));
    let residual = reloaded
        .typed_decisions
        .get(&"run-1:q2".to_string())
        .expect("the noul answer is in the record");
    assert_eq!(residual.cone_residual, Some(0.513));
}

#[test]
fn the_citation_gate_fails_the_build_on_an_unverifiable_doi() {
    let store = a_review();
    let protocol = store.active_protocol().cloned().unwrap();

    // A resolver that knows nothing: the reference cannot be verified.
    struct KnowsNothing;
    impl ReferenceResolver for KnowsNothing {
        fn resolve(&self, _doi: &str) -> Result<VerifiedReference, ResolveError> {
            Err(ResolveError::NotFound)
        }
    }
    struct NoRetractions;
    impl citation::RetractionCheck for NoRetractions {
        fn is_retracted(&self, _doi: &str) -> Result<bool, ResolveError> {
            Ok(false)
        }
    }

    let error = citation::gate(&store, &KnowsNothing, &NoRetractions, &protocol).unwrap_err();
    match error {
        GateError::Rejected { rejections } => {
            assert_eq!(rejections.len(), 1);
            assert!(
                matches!(&rejections[0], citation::Rejection::Unverifiable { key, .. } if key == "smith2020")
            );
        }
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[test]
fn the_citation_gate_passes_a_verified_pre_cutoff_reference() {
    let store = a_review();
    let protocol = store.active_protocol().cloned().unwrap();

    struct KnowsIt;
    impl ReferenceResolver for KnowsIt {
        fn resolve(&self, doi: &str) -> Result<VerifiedReference, ResolveError> {
            Ok(VerifiedReference {
                doi: doi.to_string(),
                title: "The included study".into(),
                year: 2020,
                retracted: false,
            })
        }
    }
    struct NoRetractions;
    impl citation::RetractionCheck for NoRetractions {
        fn is_retracted(&self, _doi: &str) -> Result<bool, ResolveError> {
            Ok(false)
        }
    }

    let report =
        citation::gate(&store, &KnowsIt, &NoRetractions, &protocol).expect("the gate passes");
    assert_eq!(report.checked, 1);
    assert_eq!(report.accepted, vec!["smith2020".to_string()]);
}

#[test]
fn the_certainty_is_downgraded_by_the_studys_risk_of_bias() {
    let store = a_review();
    let grade = crate::review::appraisal::grade_outcome(&store, "latency");
    assert_eq!(
        grade.certainty,
        Certainty::Low,
        "a high risk of bias takes two levels"
    );
}

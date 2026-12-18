//! Public-API integration tests: the conflict-aware answer path (Orca item 362, slice 2).
//!
//! The in-crate unit tests can pass while the public surface is still missing what an external
//! ask endpoint needs, so this file goes through `iotadb::memory::…` only - the same rule
//! `tests/doctree_citation.rs` states. Seeds come from `tests/fixtures/conflict-resolution/`
//! (slice 1's data-only manifest): byte ranges are computed with `text.find(quote)` at load
//! time, never hand-written, so a fixture cannot drift out of sync with the citation verifier.

use std::fs;
use std::path::PathBuf;

use iotadb::memory::citation::{verify, CitationError};
use iotadb::memory::conflict::{
    Answer, ResolutionRule, Verdict, CLAIM_SUBJECT_KEY, CLAIM_VALUE_KEY,
};
use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use iotadb::memory::{MemoryOp, MemoryRecord, MemoryStore, Methodology, RetrieveResult};

fn ctx() -> iotadb::memory::access::QueryContext<'static> {
    iotadb::memory::access::QueryContext::from_launch_env()
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/conflict-resolution")
}

#[derive(Clone, Debug)]
struct SeedDoc {
    id: usize,
    path: String,
    source_id: String,
    session: usize,
    turn: usize,
    subject: String,
    value: String,
    quote: String,
}

#[derive(Clone, Debug)]
struct SeedCase {
    query: String,
    documents: Vec<SeedDoc>,
    resolved: bool,
    rule: Option<String>,
    winner: Option<usize>,
    loser: Option<usize>,
    answer_from_record: Option<usize>,
    citations: Vec<usize>,
}

fn seed_root() -> Value {
    let text = fs::read_to_string(fixture_dir().join("seed.json")).expect("seed.json is present");
    parse_json(&text).expect("seed.json parses")
}

fn u(term: &Value, key: &str) -> usize {
    term.get(key)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("seed field {key} is a number")) as usize
}

fn s(term: &Value, key: &str) -> String {
    term.get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("seed field {key} is a string"))
        .to_string()
}

fn case(name: &str) -> SeedCase {
    let root = seed_root();
    let raw = root
        .get("cases")
        .and_then(Value::as_array)
        .expect("cases array")
        .iter()
        .find(|c| c.get("name").and_then(Value::as_str) == Some(name))
        .unwrap_or_else(|| panic!("seed case {name}"));
    let documents = raw
        .get("documents")
        .and_then(Value::as_array)
        .expect("documents")
        .iter()
        .map(|doc| SeedDoc {
            id: u(doc, "id"),
            path: s(doc, "path"),
            source_id: s(doc, "source_id"),
            session: u(doc, "session"),
            turn: u(doc, "turn"),
            subject: s(doc, "subject"),
            value: s(doc, "value"),
            quote: s(doc, "quote"),
        })
        .collect();
    let expect = raw.get("expect").expect("expect block");
    let citations = expect
        .get("citations")
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_u64)
                .map(|id| id as usize)
                .collect()
        })
        .unwrap_or_default();
    SeedCase {
        query: s(raw, "query"),
        documents,
        resolved: expect
            .get("resolved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        rule: expect
            .get("rule")
            .and_then(Value::as_str)
            .map(str::to_string),
        winner: expect
            .get("winner")
            .and_then(Value::as_u64)
            .map(|n| n as usize),
        loser: expect
            .get("loser")
            .and_then(Value::as_u64)
            .map(|n| n as usize),
        answer_from_record: expect
            .get("answer_from_record")
            .and_then(Value::as_u64)
            .map(|n| n as usize),
        citations,
    }
}

/// The store assigns ids by insertion order (`MemoryStore::add` renumbers), so the seed's id is
/// a label and the test resolves it to the store id by document order.
fn store_id(case: &SeedCase, seed_id: usize) -> usize {
    case.documents
        .iter()
        .position(|doc| doc.id == seed_id)
        .unwrap_or_else(|| panic!("seed id {seed_id} names a document"))
}

fn record(doc: &SeedDoc) -> MemoryRecord {
    let text = fs::read_to_string(fixture_dir().join(&doc.path)).expect("seed document");
    assert!(
        text.contains(&doc.quote),
        "the seed quote must be an exact substring of {}",
        doc.path
    );
    MemoryRecord::from_text(
        doc.id,
        doc.session,
        doc.turn,
        Some(doc.source_id.clone()),
        false,
        text,
    )
    .with_metadata(CLAIM_SUBJECT_KEY, doc.subject.clone())
    .with_metadata(CLAIM_VALUE_KEY, doc.value.clone())
}

fn store_for(case: &SeedCase) -> MemoryStore {
    MemoryStore::from_records(case.documents.iter().map(record).collect())
}

/// T1: two disagreeing documents return ONE answer, both citations and a conflict carrying the
/// winning rule. Mutation it pins: removing the assembly from the answer path returns one
/// citation and no record.
#[test]
fn two_documents_that_disagree_return_one_answer_with_both_citations() {
    let case = case("recency");
    let store = store_for(&case);
    let report = store.answer(&ctx(), &case.query, 10);

    assert_eq!(
        report.conflicts.len(),
        1,
        "one diverging subject, one record"
    );
    assert!(case.resolved, "the seed expects a resolved pair");
    assert_eq!(case.rule.as_deref(), Some("recency"));
    let conflict = &report.conflicts[0];
    assert_eq!(conflict.subject, "beacon.charge_time");
    assert_eq!(
        conflict.verdict,
        Verdict::Resolved(ResolutionRule::Recency),
        "the only rule with inputs orders the pair"
    );
    assert_eq!(conflict.rule(), Some(ResolutionRule::Recency));
    assert_eq!(
        conflict.winner().map(|side| side.record_id),
        Some(store_id(&case, case.winner.expect("seed winner")))
    );
    assert_eq!(
        conflict.loser().map(|side| side.record_id),
        Some(store_id(&case, case.loser.expect("seed loser")))
    );

    assert_eq!(report.citations.len(), 2, "both citations, always");
    let expected: Vec<usize> = case.citations.clone();
    for (position, seed_id) in expected.iter().enumerate() {
        let side = &conflict.sides[position];
        assert_eq!(
            side.record_id,
            store_id(&case, *seed_id),
            "citations are in side order (winner first)"
        );
        assert_eq!(report.citations[position], side.citation);
    }
    for side in &conflict.sides {
        let record = store.record(side.record_id).expect("the side's record");
        verify(&side.citation, &record.text).expect("every citation verifies against its record");
    }

    match &report.answer {
        Answer::Span(span) => assert_eq!(
            span.record_id,
            Some(store_id(
                &case,
                case.answer_from_record.expect("seed answer record")
            )),
            "the answer comes from the winner, not from whichever sentence ranked first"
        ),
        other => panic!("expected the winner's sentence, got {other:?}"),
    }

    // The Qa arm routes through the same assembly, so a caller using retrieve() sees the
    // same conflict record - the mutation this test pins is "the assembly is removed".
    match store
        .retrieve(&ctx(), Methodology::Qa { head: None }, &case.query, 10)
        .result
    {
        RetrieveResult::Qa {
            report: qa_report,
            answer,
            ..
        } => {
            assert_eq!(
                qa_report.conflicts.len(),
                1,
                "the Qa arm carries the record"
            );
            assert_eq!(answer.as_deref(), qa_report.answer_text());
        }
        _ => panic!("Methodology::Qa returns RetrieveResult::Qa"),
    }
}

/// T2: removing the losing document removes the record and keeps the answer. Mutation it pins:
/// a persisted/cached conflict set, or an `is_searchable` that stops filtering retracted ids.
#[test]
fn removing_the_losing_document_removes_the_record_and_keeps_the_answer() {
    let case = case("recency");
    let mut store = store_for(&case);
    let before = store.answer(&ctx(), &case.query, 10);
    assert_eq!(before.conflicts.len(), 1);

    let loser = store_id(&case, case.loser.expect("seed loser"));
    assert!(store.retract(loser), "the loser is retractable");

    let after = store.answer(&ctx(), &case.query, 10);
    assert!(
        after.conflicts.is_empty(),
        "nothing is persisted: the pair cannot form, so no record is emitted"
    );
    assert_eq!(
        before.answer_text(),
        after.answer_text(),
        "the winner's sentence was already the answer"
    );
    assert!(
        store.record(loser).is_some(),
        "history is kept - only the conflict disappears"
    );
}

/// T3: a tie with no rule is reported unresolved, never silently picked. Mutation it pins:
/// falling back to `resolve_by_max`/`max_by_key` (or the qa ranking) on a tie.
#[test]
fn a_tie_with_no_rule_is_unresolved_not_picked() {
    let case = case("tie");
    let store = store_for(&case);
    let report = store.answer(&ctx(), &case.query, 10);

    assert_eq!(report.conflicts.len(), 1);
    assert!(!case.resolved, "the seed expects a tie");
    let conflict = &report.conflicts[0];
    assert_eq!(conflict.verdict, Verdict::Unresolved);
    assert!(conflict.winner().is_none(), "a tie chooses nothing");
    assert!(conflict.loser().is_none());
    assert!(conflict.rule().is_none());
    assert_eq!(report.citations.len(), 2, "both citations survive a tie");

    let ids: Vec<usize> = conflict.sides.iter().map(|side| side.record_id).collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    assert_eq!(ids, sorted, "record-id order when unresolved");

    match &report.answer {
        Answer::Unresolved(statement) => {
            for document in &case.documents {
                assert!(
                    statement.contains(&document.source_id),
                    "the unresolved statement names {}: {statement}",
                    document.source_id
                );
            }
            for side in &conflict.sides {
                assert_ne!(
                    statement, &side.citation.quote,
                    "never one side's sentence dressed as the answer"
                );
            }
        }
        other => panic!("expected an unresolved statement, got {other:?}"),
    }
}

/// T4: every citation verifies against its record; a one-byte shift does not. Mutation it pins:
/// citations built from the query or the hit index instead of the record text.
#[test]
fn every_citation_verifies_and_a_mutated_quote_does_not() {
    let case = case("recency");
    let store = store_for(&case);
    let report = store.answer(&ctx(), &case.query, 10);
    assert!(!report.conflicts.is_empty());
    let mut checked = 0;
    for conflict in &report.conflicts {
        for side in &conflict.sides {
            let record = store.record(side.record_id).expect("the side's record");
            verify(&side.citation, &record.text).expect("the citation verifies");
            let mut shifted = side.citation.clone();
            shifted.byte_range = (shifted.byte_range.0 + 1, shifted.byte_range.1 + 1);
            assert!(
                matches!(
                    verify(&shifted, &record.text),
                    Err(CitationError::TextMismatch { .. })
                ),
                "a shifted range no longer quotes the text"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 2, "both sides were checked");
}

/// T6: a superseded document is not a conflict side - the store already decided at write time.
/// Mutation it pins: bypassing `is_searchable` by reading records directly.
#[test]
fn a_superseded_document_is_not_a_conflict_side() {
    let case = case("recency");
    let first = record(&case.documents[0]);
    let second = record(&case.documents[1]);

    // Control: with both live the pair IS a conflict, so the assertion below is not vacuous.
    let both = MemoryStore::from_records(vec![first.clone(), second.clone()]);
    assert_eq!(both.answer(&ctx(), &case.query, 10).conflicts.len(), 1);

    let mut store = MemoryStore::from_records(Vec::new());
    store.add(first);
    store.apply_recorded(second, &MemoryOp::Supersede { supersedes: 0 });

    let report = store.answer(&ctx(), &case.query, 10);
    assert!(
        report.conflicts.is_empty(),
        "a superseded record leaves search results, so it cannot be a side"
    );
    assert!(
        report.citations.len() <= 1,
        "only the live record can be cited"
    );
    for citation in &report.citations {
        assert!(
            citation.source_id.ends_with(&case.documents[1].source_id),
            "the citation belongs to the live record"
        );
    }
    assert!(
        store.record(0).is_some(),
        "the superseded record stays readable"
    );
}

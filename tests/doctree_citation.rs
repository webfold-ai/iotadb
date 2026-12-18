//! Public-API integration test: can an "ask" endpoint be written against this crate today?
//!
//! The in-crate unit tests can pass while the public surface is still missing whatever an
//! external caller needs — a type that is `pub(crate)`, a method the crate keeps private, an
//! awkward gap between two modules that only shows up when you try to compose them from
//! outside. Everything below goes through `iotadb::memory::…` paths only, exactly as a downstream
//! ask endpoint would.
//!
//! The flow under test is the one the product wants: index a document, answer a question from
//! it, and hand back an exact, independently verifiable citation.

use iotadb::memory::citation::{is_valid, quote_digest, verify, ArchiveRef, SourceInfo};
use iotadb::memory::doctree::{DocTree, WalkParams};
use iotadb::memory::qa::answer_span_in_passage;

/// SYNTHETIC marked document — three pages, nested headings.
const DOC: &str = "\
<!-- page 1 -->
# Field Guide

Install the beacon and update its firmware first.
<!-- page 2 -->
## Pairing the Beacon

Pair the beacon with your phone using the sync button.
## Charging

The USB-C port charges the beacon in two hours.
<!-- page 3 -->
# Troubleshooting

Reset the beacon by holding the power button for ten seconds.
";

#[test]
fn a_downstream_caller_can_answer_a_question_and_cite_it() {
    let tree = DocTree::from_markdown(DOC);
    let question = "which button pairs the beacon with the phone";

    // 1. Retrieve.
    let hits = tree.search(
        question,
        WalkParams {
            trigger_pages: 1,
            ..WalkParams::default()
        },
    );
    assert!(
        !hits.is_empty(),
        "the walk must return something to answer from"
    );
    let hit = &hits[0];

    // 2. Extract an answer from the winning section, with its coordinates.
    let section = tree.section_text(hit.node_id);
    let span = answer_span_in_passage(question, section).expect("an answering sentence");
    assert_eq!(
        &section[span.byte_range.0..span.byte_range.1],
        span.answer,
        "the span must slice back to exactly the answer"
    );

    // 3. Cite it — the citation is checkable by anyone holding the document.
    let source = SourceInfo::new("guide-2026-10").with_archive(ArchiveRef {
        warc_file: "guide.warc.gz".into(),
        record_id: "rec-0042".into(),
        offset: 8192,
        length: 128,
        payload_digest: "0badf00d".into(),
    });
    let citation =
        iotadb::memory::citation::cite_from_tree_hit(&tree, hit, &source, Some(span.byte_range))
            .expect("a clean range cites");

    assert_eq!(citation.quote, span.answer, "the quote IS the answer");
    assert_eq!(citation.source_id, "guide-2026-10");
    assert!(
        citation.page_range.is_some(),
        "a marked document has page numbers"
    );
    let (start, end) = citation.byte_range;
    assert_eq!(
        &DOC[start..end],
        citation.quote,
        "absolute range into the document"
    );
    assert_eq!(citation.quote_sha, quote_digest(&citation.quote));

    // 4. Verify — the part a competitor's fuzzy match cannot do.
    assert_eq!(
        verify(&citation, DOC),
        Ok(()),
        "a fresh citation must verify"
    );
    assert!(is_valid(&citation, DOC));

    // 5. And it stops verifying the moment the document stops saying this.
    let mut edited = DOC.to_string();
    let at = start + 5;
    edited.replace_range(at..at + 1, "Z");
    assert!(
        !is_valid(&citation, &edited),
        "one edited character must break it"
    );
}

/// The memory side needs the same shape, and it must not need a second lookup for provenance.
#[test]
fn a_downstream_caller_can_answer_from_memory_and_cite_the_record() {
    const SOURCE: &str =
        "Alice leads the payments team in Berlin. The ledger reconciles nightly. Bob audits it.";
    let record = iotadb::memory::MemoryRecord::from_text_with_raw(
        0,
        1,
        4,
        Some("D3:4".to_string()),
        false,
        SOURCE,
        SOURCE,
    )
    .with_metadata("source", "loader-a");
    let store = iotadb::memory::MemoryStore::from_records(vec![record]);

    let question = "Who leads the payments team?";
    let hits = store.search(
        &iotadb::memory::access::QueryContext::from_launch_env(),
        question,
        1,
        3,
        &iotadb::memory::FusionModel::default(),
    );
    let hit = &hits[0];
    // Provenance rides the hit — no store.record(hit.id) needed just to name the source.
    assert_eq!(hit.source_id.as_deref(), Some("D3:4"));
    assert_eq!(hit.metadata_get("source"), Some("loader-a"));

    let span = iotadb::memory::qa::answer_span(question, &hits, &store).expect("an answer");
    let raw = store
        .record(span.record_id.expect("record id"))
        .and_then(iotadb::memory::MemoryRecord::raw_payload)
        .expect("raw payload");
    assert_eq!(&raw[span.byte_range.0..span.byte_range.1], span.answer);

    let source = SourceInfo::new(hit.source_id.clone().expect("source id from the hit"));
    let citation = iotadb::memory::citation::cite_range(raw, &source, span.byte_range, Vec::new())
        .expect("a clean range cites");
    assert_eq!(citation.quote, span.answer);
    assert_eq!(verify(&citation, raw), Ok(()));
}

/// The benchmark arm's two halves must compose from outside the crate too: a structure can be
/// exported and re-imported without any private help.
#[test]
fn a_downstream_caller_can_round_trip_structure_through_pageindex_json() {
    let pages: Vec<String> = vec![
        "Alpha chapter about widgets.\n".to_string(),
        "Beta chapter about sprockets.\n".to_string(),
        "Gamma chapter about bearings.\n".to_string(),
    ];
    let text = DocTree::document_from_pages(&pages);
    assert_eq!(text.matches("<!-- page ").count(), 3);

    // Build from a PageIndex-shaped tree (as an external structure would).
    let external = r#"[{"title":"Widgets","start_index":1,"end_index":1,"summary":"Widgets."},
        {"title":"Sprockets","start_index":2,"end_index":2,"summary":"Sprockets."}]"#;
    let imported = DocTree::from_pageindex_json(external, &pages).expect("imports");

    // Export ours and re-import it: same node count, same titles, same pages.
    let exported = imported.to_pageindex_json_string();
    let reimported = DocTree::from_pageindex_json(&exported, &pages).expect("re-imports");
    assert_eq!(reimported.len(), imported.len());
    for (a, b) in imported.nodes().iter().zip(reimported.nodes()) {
        assert_eq!(a.title, b.title);
        assert_eq!(a.page_range, b.page_range);
    }
}

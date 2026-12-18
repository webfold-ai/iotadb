//! Closed-form QA: extractive answerer + string-law judge. Zero model calls.
//!
//! The LLM judge in mem0's benchmark suite is an adaptation, not the original metric: LoCoMo's
//! own ground-truth scoring is F1/exact-match over short factual answers. At that metric class
//! the judge is a pure predicate on two strings (`BND-1` law shape) and the answerer for
//! single-hop factual questions is extractive — a fixed lift (tokenize) plus an argmax read.
//! This module is the end-to-end O(1)-per-cell pipeline: retrieve → extract → judge.
//!
//! Honest scope: this is the *floor* pipeline. It measures how much of an end-to-end memory
//! benchmark is retrieval versus generation. It does not paraphrase, resolve coreference, or
//! abstain intelligently; where those abilities bind, the number is a boundary, not a ceiling.

use crate::memory::{BenchmarkCase, FusionModel, MemoryStore};

// The deterministic hashed-feature cosine, re-exported: the benchmark binaries that measure
// similarity floors are QA arms, and this is the floor they all share.
pub use crate::memory::hashed_cosine;
use std::time::{Duration, Instant};

/// One judged answer.
#[derive(Clone, Copy, Debug)]
pub struct Verdict {
    /// Gold answer tokens all present in the produced answer (the `answer_supported` law,
    /// min-2 tolerance for multi-token golds).
    pub supported: bool,
    /// Token F1 between produced and gold after tokenize normalization.
    pub f1: f64,
}

/// The judge: a pure predicate pair on (produced, gold). No model, no sweep.
#[must_use]
pub fn judge(produced: &str, gold: &str) -> Verdict {
    let produced_tokens = crate::lex_bm25::lex_bm25_tokenize(produced);
    let gold_tokens = crate::lex_bm25::lex_bm25_tokenize(gold);
    if produced_tokens.is_empty() || gold_tokens.is_empty() {
        return Verdict {
            supported: false,
            f1: 0.0,
        };
    }
    let overlap = gold_tokens
        .iter()
        .filter(|token| produced_tokens.contains(token))
        .count();
    let supported = overlap >= gold_tokens.len().min(2);
    let precision = overlap as f64 / produced_tokens.len() as f64;
    let recall = overlap as f64 / gold_tokens.len() as f64;
    let f1 = if precision + recall > 0.0 {
        2.0 * precision * recall / (precision + recall)
    } else {
        0.0
    };
    Verdict { supported, f1 }
}

/// Splits a record text into sentences on terminal punctuation; each sentence carries its byte offset into `text`.
///
/// The offset is what lets an answer be *located* rather than merely returned: slicing
/// `text[range.0..range.1]` yields exactly the sentence. Walks bytes looking for the three
/// ASCII terminators, so it never splits inside a multi-byte character (every UTF-8
/// continuation byte is >= 0x80).
///
/// A line that STARTS with `#` also ends a sentence. Without that, a markdown heading runs
/// into the sentence under it — a heading carries no terminal punctuation, so
/// `"## Bluetooth Pairing\n\nPair the left cup..."` came out as one "sentence" and the
/// extractive answer quoted the heading along with the text. Offsets stay exact either way;
/// this only makes the boundary where a reader would put it.
#[must_use]
pub fn sentences_with_offsets(text: &str) -> Vec<(usize, &str)> {
    let bytes = text.as_bytes();
    let mut out: Vec<(usize, &str)> = Vec::new();
    let mut start = 0usize;
    let mut cursor = 0usize;
    // True while the cursor is inside a heading line, so the line end closes that sentence.
    let mut in_heading = false;
    while cursor <= bytes.len() {
        let at_end = cursor == bytes.len();
        // `at_end` first: indexing past the end is the normal terminating case.
        let byte = if at_end { 0u8 } else { bytes[cursor] };
        let at_line_start = cursor == 0 || (cursor > 0 && bytes[cursor - 1] == b'\n');
        let heading_start = !at_end && byte == b'#' && at_line_start;
        let heading_end = in_heading && !at_end && byte == b'\n';
        let terminal = !at_end && matches!(byte, b'.' | b'!' | b'?');
        if at_end || terminal || heading_start || heading_end {
            let part = &text[start..cursor];
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                let lead = part.len() - part.trim_start().len();
                out.push((start + lead, trimmed));
            }
            // A heading's '#' belongs to the heading's sentence, not the one before it.
            start = if heading_start { cursor } else { cursor + 1 };
            in_heading = heading_start;
        }
        cursor += 1;
    }
    if out.is_empty() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            let lead = text.len() - text.trim_start().len();
            out.push((lead, trimmed));
        }
    }
    out
}

/// An extracted answer together with where it lives in the passage it came from.
///
/// Slicing `passage[byte_range.0..byte_range.1]` returns exactly `answer` — the answer is a
/// span of the source, not a string that merely resembles it. That is what makes an answer
/// citable without a second lookup (see [`crate::memory::citation`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnswerSpan {
    /// The extracted sentence.
    pub answer: String,
    /// Byte range of the sentence inside the passage it was taken from.
    pub byte_range: (usize, usize),
    /// The record the passage was read from, when the span came from a store.
    pub record_id: Option<usize>,
}

/// The extractive answerer: across the top-k hits, the sentence with the highest
/// question-token overlap normalized by sentence length. `None` when no sentence shares any
/// question token — an honest abstention, scored zero.
///
/// Kept as the plain-string face; [`answer_span`] is the same read with the offsets kept.
#[must_use]
pub fn answer(question: &str, hits: &[crate::memory::Hit], store: &MemoryStore) -> Option<String> {
    answer_span(question, hits, store).map(|span| span.answer)
}

/// [`answer`] plus the byte range of the winning sentence inside the record it came from.
///
/// Same ranking, same abstention, same tie-break — the only difference is that the sentence
/// keeps its coordinates, so a caller can cite it without re-finding it in the source.
#[must_use]
pub fn answer_span(
    question: &str,
    hits: &[crate::memory::Hit],
    store: &MemoryStore,
) -> Option<AnswerSpan> {
    let question_tokens = crate::lex_bm25::lex_bm25_tokenize(question);
    if question_tokens.is_empty() {
        return None;
    }
    let mut best: Option<(f32, usize, &str, usize)> = None;
    for hit in hits {
        let Some(record) = store.record(hit.id) else {
            continue;
        };
        for (offset, sentence) in sentences_with_offsets(&record.text) {
            let sentence_tokens = crate::lex_bm25::lex_bm25_tokenize(sentence);
            if sentence_tokens.is_empty() {
                continue;
            }
            let overlap = question_tokens
                .iter()
                .filter(|token| sentence_tokens.contains(token))
                .count() as f32;
            let score = overlap / sentence_tokens.len() as f32;
            if overlap > 0.0 && best.is_none_or(|(b, _, _, _)| score > b) {
                best = Some((score, offset, sentence, record.id));
            }
        }
    }
    best.map(|(_, offset, sentence, record_id)| AnswerSpan {
        answer: sentence.to_string(),
        byte_range: (offset, offset + sentence.len()),
        record_id: Some(record_id),
    })
}

/// The extractive answerer over one passage, with the answer's byte range inside it.
///
/// This is the face a document or a single retrieved section wants: no store, no hits, just
/// "which span of this text answers the question".
#[must_use]
pub fn answer_span_in_passage(question: &str, passage: &str) -> Option<AnswerSpan> {
    let question_tokens = crate::lex_bm25::lex_bm25_tokenize(question);
    if question_tokens.is_empty() {
        return None;
    }
    let mut best: Option<(f32, usize, &str)> = None;
    for (offset, sentence) in sentences_with_offsets(passage) {
        let sentence_tokens = crate::lex_bm25::lex_bm25_tokenize(sentence);
        if sentence_tokens.is_empty() {
            continue;
        }
        let overlap = question_tokens
            .iter()
            .filter(|token| sentence_tokens.contains(token))
            .count() as f32;
        let score = overlap / sentence_tokens.len() as f32;
        if overlap > 0.0 && best.is_none_or(|(b, _, _)| score > b) {
            best = Some((score, offset, sentence));
        }
    }
    best.map(|(_, offset, sentence)| AnswerSpan {
        answer: sentence.to_string(),
        byte_range: (offset, offset + sentence.len()),
        record_id: None,
    })
}

/// Aggregate closed-form QA metrics for a case list.
#[derive(Clone, Debug)]
pub struct QaEvaluation {
    /// Number of parsed cases.
    pub cases: usize,
    /// Fraction of cases whose produced answer contains the gold answer tokens.
    pub supported_rate: f64,
    /// Mean token F1 over all cases (unanswered cases score zero).
    pub mean_f1: f64,
    /// Fraction of cases with retrieval support in top-k (continuity with `evaluate`).
    pub support_at_k: f64,
    /// Fraction of cases where the answerer abstained (no overlap).
    pub abstain_rate: f64,
    /// Mean retrieve+extract duration per case.
    pub search_time: Duration,
}

/// End-to-end closed-form QA evaluation: retrieve → extract → judge, zero model calls.
#[must_use]
pub fn evaluate_qa(cases: &[BenchmarkCase], k: usize, fusion: &FusionModel) -> QaEvaluation {
    let mut supported = 0usize;
    let mut f1_total = 0.0f64;
    let mut retrieval_supported = 0usize;
    let mut abstained = 0usize;
    let mut search_nanos = 0u128;
    // Streaming law (SERVE-3): only the current group's store lives; it drops on group change.
    let mut live_group: Option<u64> = None;
    let mut store: Option<MemoryStore> = None;
    for case in cases {
        if live_group != Some(case.group_id) {
            store = Some(MemoryStore::from_records(case.memories.clone()));
            live_group = Some(case.group_id);
        }
        let store = store.as_ref().expect("group store built");
        let started = Instant::now();
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            &case.question,
            case.question_session,
            k,
            fusion,
        );
        let produced = answer(&case.question, &hits, store);
        search_nanos += started.elapsed().as_nanos();
        if hits.iter().any(|hit| {
            store
                .record(hit.id)
                .is_some_and(|r| crate::memory::answer_supported(&case.answer, r))
        }) {
            retrieval_supported += 1;
        }
        match produced {
            None => {
                abstained += 1;
            }
            Some(text) => {
                let verdict = judge(&text, &case.answer);
                if verdict.supported {
                    supported += 1;
                }
                f1_total += verdict.f1;
            }
        }
    }
    let cases_len = cases.len().max(1) as f64;
    QaEvaluation {
        cases: cases.len(),
        supported_rate: supported as f64 / cases_len,
        mean_f1: f1_total / cases_len,
        support_at_k: retrieval_supported as f64 / cases_len,
        abstain_rate: abstained as f64 / cases_len,
        search_time: Duration::from_nanos((search_nanos / cases.len().max(1) as u128) as u64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MemOpsPolicy, MemoryOp, MemoryRecord};

    #[test]
    fn judge_containment_and_f1() {
        let verdict = judge("Alice lives in Paris with Bob", "Paris");
        assert!(verdict.supported);
        // produced = {alice, lives, in, paris, with, bob} (6), gold = {paris} (1):
        // precision 1/6, recall 1/1 → F1 = 2/7.
        assert!((verdict.f1 - 2.0 / 7.0).abs() < 1e-9);
        let miss = judge("Bob races sailboats", "Paris");
        assert!(!miss.supported);
        assert!(miss.f1 < 1e-9);
        // Punctuation and case are normalized away; containment and F1 still hold.
        let loose = judge("She said: PARIS!", "paris.");
        assert!(loose.supported);
        // produced = {she, said, paris} (3), gold = {paris}: F1 = 0.5.
        assert!((loose.f1 - 0.5).abs() < 1e-9);
        let exact = judge("paris", "Paris.");
        assert!((exact.f1 - 1.0).abs() < 1e-9);
    }

    #[test]
    fn answerer_picks_the_overlapping_sentence() {
        let mut store = MemoryStore::from_records(Vec::new());
        let policy = MemOpsPolicy::default();
        store.ingest(
            MemoryRecord::from_text(0, 0, 0, None, false, "Alice lives in Paris with Bob."),
            &policy,
        );
        store.ingest(
            MemoryRecord::from_text(1, 0, 1, None, false, "Bob races sailboats on weekends."),
            &policy,
        );
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            "Where does Alice live?",
            0,
            5,
            &FusionModel::default(),
        );
        let produced = answer("Where does Alice live?", &hits, &store).expect("answer");
        assert!(produced.contains("Paris"), "got: {produced}");
        assert!(!produced.contains("sailboats"));
    }

    #[test]
    fn answerer_abstains_without_overlap() {
        let store = MemoryStore::from_records(vec![MemoryRecord::from_text(
            0,
            0,
            0,
            None,
            false,
            "Bob races sailboats on weekends.",
        )]);
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            "quantum chromodynamics",
            0,
            5,
            &FusionModel::default(),
        );
        assert!(answer("quantum chromodynamics", &hits, &store).is_none());
    }

    #[test]
    fn end_to_end_qa_scores_fixture() {
        let record =
            MemoryRecord::from_text(0, 0, 0, None, false, "Alice lives in Paris with Bob.");
        let case = BenchmarkCase {
            question: "Where does Alice live?".to_string(),
            answer: "Paris".to_string(),
            evidence: vec![],
            memories: vec![record],
            question_session: 0,
            group_id: 1,
        };
        let result = evaluate_qa(&[case], 5, &FusionModel::default());
        assert_eq!(result.cases, 1);
        assert!(
            result.supported_rate > 0.99,
            "gold must be extracted: {result:?}"
        );
        assert!(result.mean_f1 > 0.0);
        assert_eq!(result.abstain_rate, 0.0);
    }

    #[test]
    fn memop_written_stores_still_answer() {
        let mut store = MemoryStore::from_records(Vec::new());
        let policy = MemOpsPolicy::default();
        assert!(matches!(
            store.ingest(
                MemoryRecord::from_text(0, 0, 0, None, false, "Alice lives in Paris with Bob."),
                &policy
            ),
            MemoryOp::Add
        ));
        assert!(matches!(
            store.ingest(
                MemoryRecord::from_text(1, 1, 0, None, false, "Alice lives in Berlin with Bob."),
                &policy
            ),
            MemoryOp::Supersede { .. }
        ));
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            "Where does Alice live?",
            1,
            5,
            &FusionModel::default(),
        );
        let produced = answer("Where does Alice live?", &hits, &store).expect("answer");
        let verdict = judge(&produced, "Berlin");
        assert!(
            verdict.supported,
            "supersede-soft must keep Berlin answerable: {produced}"
        );
    }
    /// The span face must agree with the string face, and the returned range must slice the
    /// passage back to exactly the answer.
    #[test]
    fn answer_span_slices_back_to_exactly_the_answer() {
        const PASSAGE: &str = "Alice works at Acme Corp in Berlin. She leads the payments team. Berlin hosts the office.";
        let span = answer_span_in_passage("Where does Alice work?", PASSAGE)
            .expect("a sentence shares a question token");
        assert_eq!(&PASSAGE[span.byte_range.0..span.byte_range.1], span.answer);
        assert!(PASSAGE.contains(&span.answer));
        assert!(span.answer.contains("Acme"));
        assert_eq!(span.record_id, None, "a passage span has no record id");

        // Offsets survive multi-byte text: the range still slices to the answer.
        const UNICODE: &str =
            "Le café est très calme. Il faut payer 12 € pour l'entrée. Merci beaucoup.";
        let span = answer_span_in_passage("combien pour l'entrée", UNICODE).expect("a span");
        assert_eq!(&UNICODE[span.byte_range.0..span.byte_range.1], span.answer);
        assert!(UNICODE.is_char_boundary(span.byte_range.0));
        assert!(UNICODE.is_char_boundary(span.byte_range.1));
    }

    #[test]
    fn answer_span_matches_the_string_answerer_and_keeps_the_record() {
        let mut store = MemoryStore::from_records(Vec::new());
        let policy = MemOpsPolicy::default();
        store.ingest(
            MemoryRecord::from_text(
                0,
                1,
                0,
                None,
                false,
                "Alice lives in Berlin. Bob rides a bike.",
            ),
            &policy,
        );
        store.ingest(
            MemoryRecord::from_text(1, 1, 1, None, false, "Carol deploys the invoice pipeline."),
            &policy,
        );
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            "Where does Alice live?",
            1,
            5,
            &FusionModel::default(),
        );
        let plain = answer("Where does Alice live?", &hits, &store).expect("answer");
        let span = answer_span("Where does Alice live?", &hits, &store).expect("span");
        assert_eq!(
            span.answer, plain,
            "the span face must not change the ranking"
        );
        let record = store
            .record(span.record_id.expect("record id"))
            .expect("record");
        assert_eq!(
            &record.text[span.byte_range.0..span.byte_range.1],
            span.answer,
            "slicing the source record by the returned range yields exactly the answer"
        );
    }

    /// A heading carries no terminal punctuation, so without an explicit boundary the
    /// sentence under it is quoted together with the heading line.
    #[test]
    fn a_heading_line_ends_its_own_sentence() {
        let text = "## Bluetooth Pairing\n\nPair the left cup with your phone.\n";
        let spans = sentences_with_offsets(text);
        let parts: Vec<&str> = spans.iter().map(|(_, s)| *s).collect();
        assert_eq!(
            parts,
            vec!["## Bluetooth Pairing", "Pair the left cup with your phone"]
        );
        for (offset, sentence) in spans {
            assert_eq!(&text[offset..offset + sentence.len()], sentence);
        }
        // And the answerer returns the sentence, not the heading plus the sentence.
        let span = answer_span_in_passage("pair the left cup with phone", text).expect("an answer");
        assert_eq!(span.answer, "Pair the left cup with your phone");
        assert_eq!(&text[span.byte_range.0..span.byte_range.1], span.answer);
        // Prose that merely contains a hash mid-line is untouched.
        let inline = "Issue #42 was fixed. The fix shipped.";
        let parts: Vec<&str> = sentences_with_offsets(inline)
            .iter()
            .map(|(_, s)| *s)
            .collect();
        assert_eq!(parts, vec!["Issue #42 was fixed", "The fix shipped"]);
    }

    #[test]
    fn answer_span_abstains_exactly_when_answer_does() {
        let mut store = MemoryStore::from_records(Vec::new());
        let policy = MemOpsPolicy::default();
        store.ingest(
            MemoryRecord::from_text(0, 1, 0, None, false, "Alice lives in Berlin."),
            &policy,
        );
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            "Where does Alice live?",
            1,
            5,
            &FusionModel::default(),
        );
        // No shared token: both faces abstain, the span face returns None rather than a guess.
        assert_eq!(answer("zzz qqq", &hits, &store), None);
        assert_eq!(answer_span("zzz qqq", &hits, &store), None);
        assert_eq!(
            answer_span_in_passage("zzz qqq", "Alice lives in Berlin."),
            None
        );
    }

    #[test]
    fn sentence_offsets_cover_the_whole_passage() {
        let text = "One. Two! Three?";
        let spans = sentences_with_offsets(text);
        let parts: Vec<&str> = spans.iter().map(|(_, s)| *s).collect();
        assert_eq!(parts, vec!["One", "Two", "Three"]);
        for (offset, sentence) in spans {
            assert_eq!(&text[offset..offset + sentence.len()], sentence);
        }
        // A passage with no terminators is one sentence covering the trimmed text.
        let text = "  just one sentence  ";
        let single = sentences_with_offsets(text);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].0, 2);
        assert_eq!(single[0].1, "just one sentence");
        assert_eq!(
            &text[single[0].0..single[0].0 + single[0].1.len()],
            single[0].1
        );
    }
}

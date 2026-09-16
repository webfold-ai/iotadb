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

use crate::{BenchmarkCase, FusionModel, MemoryStore};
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
    let produced_tokens = crate::tokenize(produced);
    let gold_tokens = crate::tokenize(gold);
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

/// Split a record text into sentences on terminal punctuation.
fn sentences(text: &str) -> Vec<&str> {
    let parts: Vec<&str> = text
        .split(['.', '!', '?'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        vec![text.trim()]
    } else {
        parts
    }
}

/// The extractive answerer: across the top-k hits, the sentence with the highest
/// question-token overlap normalized by sentence length. `None` when no sentence shares any
/// question token — an honest abstention, scored zero.
#[must_use]
pub fn answer(question: &str, hits: &[crate::Hit], store: &MemoryStore) -> Option<String> {
    let question_tokens = crate::tokenize(question);
    if question_tokens.is_empty() {
        return None;
    }
    let mut best: Option<(f32, &str)> = None;
    for hit in hits {
        let Some(record) = store.record(hit.id) else {
            continue;
        };
        for sentence in sentences(&record.text) {
            let sentence_tokens = crate::tokenize(sentence);
            if sentence_tokens.is_empty() {
                continue;
            }
            let overlap = question_tokens
                .iter()
                .filter(|token| sentence_tokens.contains(token))
                .count() as f32;
            let score = overlap / sentence_tokens.len() as f32;
            if overlap > 0.0 && best.map_or(true, |(b, _)| score > b) {
                best = Some((score, sentence));
            }
        }
    }
    best.map(|(_, sentence)| sentence.to_string())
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
        let hits = store.search(&case.question, case.question_session, k, fusion);
        let produced = answer(&case.question, &hits, store);
        search_nanos += started.elapsed().as_nanos();
        if hits.iter().any(|hit| {
            store
                .record(hit.id)
                .is_some_and(|r| crate::answer_supported(&case.answer, r))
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
    use crate::{MemOpsPolicy, MemoryOp, MemoryRecord};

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
        let hits = store.search("Where does Alice live?", 0, 5, &FusionModel::default());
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
        let hits = store.search("quantum chromodynamics", 0, 5, &FusionModel::default());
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
        let hits = store.search("Where does Alice live?", 1, 5, &FusionModel::default());
        let produced = answer("Where does Alice live?", &hits, &store).expect("answer");
        let verdict = judge(&produced, "Berlin");
        assert!(
            verdict.supported,
            "supersede-soft must keep Berlin answerable: {produced}"
        );
    }
}

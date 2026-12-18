//! Closed-form span scoring: the extractive answerer's read, fit from sentence-level
//! supervision in one ridge solve. Zero model calls, zero gradients (`SEED-2`).
//!
//! [`crate::memory::qa::answer`] ranks candidate sentences by a single hand-set signal (normalized
//! question-token overlap). This module keeps the same sentence enumeration and the same honest
//! abstention, but widens the read to a fixed 6-dim lift ([`SpanFeatures`]) and fits the ranking
//! weights closed-form ([`SpanRidge`]) — the same `XᵀX + λI` normal-equations read as
//! `FusionModel::fit` (`memoryfold/src/lib.rs`), one SPD solve, no iteration.
//!
//! The lift is a fixed type choice (`FACE-2`): six deterministic functions of the
//! (question, sentence, case-local store) triple. Only the read is fit, and only on the train
//! split ([`evaluate`] reports held-out separately).
//!
//! Real-data commands (the numbers these print are the results; synthetic tests are wiring only):
//! ```text
//! cargo test -p memoryfold spanscore_real_data_locomo -- --ignored --nocapture
//! cargo test -p memoryfold spanscore_real_data_longmemeval -- --ignored --nocapture
//! ```

use crate::memory::{BenchmarkCase, FusionModel, Hit, MemoryStore};
use wirefold::Table;

/// The ridge penalty [`evaluate`] uses when fitting the span read. Features are O(1)-sized and
/// the train split contributes tens of thousands of rows, so this is light regularization only.
pub const SPAN_RIDGE_LAMBDA: f64 = 1.0;

/// Fixed 6-dim lift of one candidate sentence (`FACE-2` — no learned component):
/// 0. normalized question-token overlap (overlap count / sentence token count — the
///    [`crate::memory::qa::answer`] signal),
/// 1. question-token coverage (fraction of unique question tokens present),
/// 2. sentence token count, clamped at 50, divided by 50,
/// 3. idf-sum over overlapping tokens: `ln((1+store_len)/(1+df))` with df from the case-local
///    store's token postings (exact document frequency over the store's records),
/// 4. is-first-sentence flag of its record,
/// 5. restatement flag: ≥60% of question tokens present AND no sentence token outside the
///    question tokens.
#[derive(Clone, Copy, Debug)]
pub struct SpanFeatures {
    /// The six lift coordinates.
    pub dims: [f64; 6],
}

impl SpanFeatures {
    /// Compute the lift for one sentence. `first` marks the record's first sentence.
    #[must_use]
    pub fn new(
        question_tokens: &[String],
        sentence: &str,
        first: bool,
        df: &Table<String, i64>,
        store_len: usize,
    ) -> Self {
        let sentence_tokens = crate::lex_bm25::lex_bm25_tokenize(sentence);
        let mut overlap = 0usize;
        let mut idf_sum = 0.0f64;
        for token in question_tokens {
            if sentence_tokens.contains(token) {
                overlap += 1;
                let document_frequency = df.get(token).copied().unwrap_or(0) as f64;
                idf_sum += bm25::idf(document_frequency, store_len as f64);
            }
        }
        let coverage = overlap as f64 / question_tokens.len().max(1) as f64;
        let normalized = overlap as f64 / sentence_tokens.len().max(1) as f64;
        let outside = sentence_tokens
            .iter()
            .any(|token| !question_tokens.contains(token));
        let restatement =
            (coverage >= 0.6 && !outside && !sentence_tokens.is_empty()) as i32 as f64;
        Self {
            dims: [
                normalized,
                coverage,
                (sentence_tokens.len().min(50) as f64) / 50.0,
                idf_sum,
                first as i32 as f64,
                restatement,
            ],
        }
    }
}

/// A solved span readout: `(XᵀX + λI) w = Xᵀy` in one 6×6 Gauss elimination with partial
/// pivoting. No deps, no iterations, no gradient.
#[derive(Clone, Copy, Debug)]
pub struct SpanRidge {
    weights: [f64; 6],
}

impl SpanRidge {
    /// Closed-form ridge fit. Targets are 0/1 sentence supervision (the same containment rule as
    /// [`crate::memory::qa::judge`]). `lambda` must be > 0 so the normal matrix is SPD.
    #[must_use]
    pub fn fit(samples: &[[f64; 6]], targets: &[f64], lambda: f64) -> SpanRidge {
        let mut normal = [[0.0f64; 7]; 6];
        for (row, &target) in samples.iter().zip(targets) {
            for i in 0..6 {
                for j in 0..6 {
                    normal[i][j] += row[i] * row[j];
                }
                normal[i][6] += row[i] * target;
            }
        }
        for (i, row) in normal.iter_mut().enumerate().take(6) {
            row[i] += lambda;
        }
        SpanRidge {
            weights: solve_6(normal).unwrap_or([0.0; 6]),
        }
    }

    /// The solved weights, in [`SpanFeatures`] dimension order.
    #[must_use]
    pub fn weights(&self) -> &[f64; 6] {
        &self.weights
    }

    /// Score one lifted sentence.
    #[must_use]
    pub fn score(&self, dims: &[f64; 6]) -> f64 {
        let mut total = 0.0;
        for (weight, value) in self.weights.iter().zip(dims.iter()) {
            total += weight * value;
        }
        total
    }
}

/// Gauss-Jordan with partial pivoting on a 6×7 augmented matrix.
fn solve_6(mut matrix: [[f64; 7]; 6]) -> Option<[f64; 6]> {
    for pivot in 0..6 {
        let mut best = pivot;
        for row in (pivot + 1)..6 {
            if matrix[row][pivot].abs() > matrix[best][pivot].abs() {
                best = row;
            }
        }
        if matrix[best][pivot].abs() < 1e-12 {
            return None;
        }
        if best != pivot {
            matrix.swap(best, pivot);
        }
        let divisor = matrix[pivot][pivot];
        for x in &mut matrix[pivot][pivot..] {
            *x /= divisor;
        }
        for row in 0..6 {
            if row == pivot {
                continue;
            }
            let factor = matrix[row][pivot];
            let pivot_row = matrix[pivot];
            for col in pivot..7 {
                matrix[row][col] -= factor * pivot_row[col];
            }
        }
    }
    let mut out = [0.0; 6];
    for i in 0..6 {
        out[i] = matrix[i][6];
    }
    Some(out)
}

/// Exact document frequency of every token in the case-local store, one pass over the records.
fn df_of(store: &MemoryStore) -> Table<String, i64> {
    let mut df = Table::with_capacity(store.len().saturating_mul(4));
    for id in 0..store.len() {
        let Some(record) = store.record(id) else {
            continue;
        };
        let mut seen: Vec<String> = Vec::new();
        for token in crate::lex_bm25::lex_bm25_tokenize(&record.text) {
            if !seen.contains(&token) {
                df.add(token.clone(), 1);
                seen.push(token);
            }
        }
    }
    df
}

/// Case-local store lookup by group id (same reuse law as `evaluate_qa`).
fn store_for<'a>(
    store_ids: &Table<u64, usize>,
    stores: &'a [MemoryStore],
    case: &BenchmarkCase,
) -> &'a MemoryStore {
    let index = store_ids.get(&case.group_id).copied().unwrap_or(0);
    &stores[index]
}

fn sentences(text: &str) -> Vec<&str> {
    crate::memory::qa::sentences_with_offsets(text)
        .into_iter()
        .map(|(_, sentence)| sentence)
        .collect()
}

fn unique_tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for token in crate::lex_bm25::lex_bm25_tokenize(text) {
        if !out.contains(&token) {
            out.push(token);
        }
    }
    out
}

/// The extractive answerer with the fit read: same sentence enumeration and the same honest
/// abstention as [`crate::memory::qa::answer`] (a sentence must share at least one question token),
/// but candidates rank by the ridge score instead of the single hand-set signal.
#[must_use]
pub fn answer_scored(
    question: &str,
    hits: &[Hit],
    store: &MemoryStore,
    model: &SpanRidge,
) -> Option<String> {
    answer_scored_span(question, hits, store, model).map(|span| span.answer)
}

/// [`answer_scored`] plus the byte range of the winning sentence inside its record.
///
/// Same ridge read, same honest abstention — the offsets are kept so the answer can be cited
/// without a second lookup.
#[must_use]
pub fn answer_scored_span(
    question: &str,
    hits: &[Hit],
    store: &MemoryStore,
    model: &SpanRidge,
) -> Option<crate::memory::qa::AnswerSpan> {
    let question_tokens = unique_tokens(question);
    if question_tokens.is_empty() {
        return None;
    }
    let df = df_of(store);
    let store_len = store.len();
    let mut best: Option<(f64, usize, &str, usize)> = None;
    for hit in hits {
        let Some(record) = store.record(hit.id) else {
            continue;
        };
        for (index, (offset, sentence)) in crate::memory::qa::sentences_with_offsets(&record.text)
            .iter()
            .enumerate()
        {
            let features =
                SpanFeatures::new(&question_tokens, sentence, index == 0, &df, store_len);
            let shares = features.dims[0] > 0.0 || features.dims[1] > 0.0;
            if !shares {
                continue;
            }
            let score = model.score(&features.dims);
            if best.is_none_or(|(b, _, _, _)| score > b) {
                best = Some((score, *offset, sentence, record.id));
            }
        }
    }
    best.map(
        |(_, offset, sentence, record_id)| crate::memory::qa::AnswerSpan {
            answer: sentence.to_string(),
            byte_range: (offset, offset + sentence.len()),
            record_id: Some(record_id),
        },
    )
}

/// Per-case sentence supervision for the span read, over the top-`k` hits of one case.
fn collect_samples(
    case: &BenchmarkCase,
    store: &MemoryStore,
    k: usize,
    fusion: &FusionModel,
    samples: &mut Vec<[f64; 6]>,
    targets: &mut Vec<f64>,
) {
    let hits = store.search(
        &crate::memory::access::QueryContext::from_launch_env(),
        &case.question,
        case.question_session,
        k,
        fusion,
    );
    let question_tokens = unique_tokens(&case.question);
    let df = df_of(store);
    let store_len = store.len();
    for hit in &hits {
        let Some(record) = store.record(hit.id) else {
            continue;
        };
        for (index, sentence) in sentences(&record.text).iter().enumerate() {
            let features =
                SpanFeatures::new(&question_tokens, sentence, index == 0, &df, store_len);
            let target = crate::memory::qa::judge(sentence, &case.answer).supported as i32 as f64;
            samples.push(features.dims);
            targets.push(target);
        }
    }
}

/// Fit the span read on the train fraction and score both splits. Split is deterministic: the
/// first `cases.len() * train_frac` cases train, the rest are held out. One fit over ALL train
/// sentences; held-out cases are never touched by the fit.
///
/// Returns `(train supported_rate, held-out supported_rate, held-out mean_f1)`. Abstentions
/// score as unsupported with f1 zero, matching [`crate::memory::qa::evaluate_qa`].
#[must_use]
pub fn evaluate(
    cases: &[BenchmarkCase],
    k: usize,
    fusion: &FusionModel,
    train_frac: f32,
) -> (f64, f64, f64) {
    let n_train = ((cases.len() as f32) * train_frac) as usize;
    let n_train = n_train.clamp(1, cases.len());
    // Case-local stores, built once and shared by group (same law as `evaluate_qa`).
    let mut stores: Vec<MemoryStore> = Vec::new();
    let mut store_ids: Table<u64, usize> = Table::with_capacity(cases.len().min(64));
    for case in cases {
        if store_ids.get(&case.group_id).is_none() {
            let index = stores.len();
            stores.push(MemoryStore::from_records(case.memories.clone()));
            store_ids.put(case.group_id, index);
        }
    }
    // Train: sentence supervision from the train split only, one fit.
    let mut samples: Vec<[f64; 6]> = Vec::new();
    let mut targets: Vec<f64> = Vec::new();
    for case in &cases[..n_train] {
        let store = store_for(&store_ids, &stores, case);
        collect_samples(case, store, k, fusion, &mut samples, &mut targets);
    }
    let model = SpanRidge::fit(&samples, &targets, SPAN_RIDGE_LAMBDA);
    // Score both splits with the same fitted read.
    let mut train_supported = 0usize;
    for case in &cases[..n_train] {
        let store = store_for(&store_ids, &stores, case);
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            &case.question,
            case.question_session,
            k,
            fusion,
        );
        if let Some(text) = answer_scored(&case.question, &hits, store, &model) {
            if crate::memory::qa::judge(&text, &case.answer).supported {
                train_supported += 1;
            }
        }
    }
    let mut heldout_supported = 0usize;
    let mut heldout_f1 = 0.0f64;
    for case in &cases[n_train..] {
        let store = store_for(&store_ids, &stores, case);
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            &case.question,
            case.question_session,
            k,
            fusion,
        );
        if let Some(text) = answer_scored(&case.question, &hits, store, &model) {
            let verdict = crate::memory::qa::judge(&text, &case.answer);
            if verdict.supported {
                heldout_supported += 1;
            }
            heldout_f1 += verdict.f1;
        }
    }
    let train_len = n_train.max(1) as f64;
    let heldout_len = cases.len().saturating_sub(n_train).max(1) as f64;
    (
        train_supported as f64 / train_len,
        heldout_supported as f64 / heldout_len,
        heldout_f1 / heldout_len,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SYNTHETIC — wiring check only. 20 samples with a separable pattern: the fitted read must
    /// rank the gold-shaped feature vector first.
    #[test]
    fn fit_solves_and_ranks_gold_first() {
        let mut samples: Vec<[f64; 6]> = Vec::with_capacity(20);
        let mut targets: Vec<f64> = Vec::with_capacity(20);
        for i in 0..10 {
            samples.push([0.8, 0.9, 0.2, 5.0, 0.0, 0.8]);
            targets.push(1.0);
            samples.push([0.1, 0.2, 0.6, 0.4, 1.0, 0.0]);
            targets.push(0.0);
            let _ = i;
        }
        let model = SpanRidge::fit(&samples, &targets, 1.0);
        assert!(model.weights().iter().all(|w| w.is_finite()));
        let gold = [0.9, 0.95, 0.1, 6.0, 0.0, 1.0];
        let distractor = [0.05, 0.1, 0.7, 0.2, 1.0, 0.0];
        assert!(
            model.score(&gold) > model.score(&distractor),
            "gold must outrank distractor: gold {} vs {}",
            model.score(&gold),
            model.score(&distractor)
        );
    }

    /// SYNTHETIC — the scored answerer picks the gold sentence over a longer partial-overlap one.
    /// 20 prototype samples pin the read: high coverage + idf is positive, low coverage is not.
    #[test]
    fn answer_scored_picks_gold_sentence() {
        let mut samples: Vec<[f64; 6]> = Vec::new();
        let mut targets: Vec<f64> = Vec::new();
        for _ in 0..10 {
            samples.push([0.5, 0.6, 0.5, 1.2, 0.0, 0.0]);
            targets.push(1.0);
            samples.push([0.2, 0.2, 0.6, 0.4, 1.0, 0.0]);
            targets.push(0.0);
        }
        let model = SpanRidge::fit(&samples, &targets, 0.1);
        let store = MemoryStore::from_records(vec![
            crate::memory::MemoryRecord::from_text(
                0,
                0,
                0,
                None,
                false,
                "Alice moved to Berlin in March. Alice paints portraits on Sundays.",
            ),
            crate::memory::MemoryRecord::from_text(
                1,
                0,
                1,
                None,
                false,
                "Bob enjoys sailing in summer.",
            ),
        ]);
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            "Did Alice move to Berlin?",
            0,
            5,
            &FusionModel::default(),
        );
        let answer =
            answer_scored("Did Alice move to Berlin?", &hits, &store, &model).expect("must answer");
        assert!(
            crate::memory::qa::judge(&answer, "Berlin").supported,
            "got: {answer}"
        );
    }

    /// Real data. LoCoMo subset (/tmp/locomo10.json, 1542 cases): 70/30 train/held-out split.
    /// Baseline extractive supported rate on this dataset: 0.054.
    #[test]
    #[ignore]
    fn spanscore_real_data_locomo() {
        let cases = crate::memory::load_cases("/tmp/locomo10.json").expect("load locomo");
        println!("locomo10 cases: {}", cases.len());
        let (train, heldout, f1) = evaluate(&cases, 5, &FusionModel::default(), 0.7);
        println!(
            "locomo10: train supported {train:.4} | heldout supported {heldout:.4} | heldout mean_f1 {f1:.4} (baseline supported 0.054)"
        );
    }

    /// Real data. LongMemEval-S (/tmp/longmemeval_s.json, 500 cases): 70/30 split. Baseline
    /// extractive supported rate: 0.202; retrieval support 0.844.
    #[test]
    #[ignore]
    fn spanscore_real_data_longmemeval() {
        let cases = crate::memory::load_cases("/tmp/longmemeval_s.json").expect("load longmemeval");
        println!("longmemeval_s cases: {}", cases.len());
        let (train, heldout, f1) = evaluate(&cases, 5, &FusionModel::default(), 0.7);
        println!(
            "longmemeval_s: train supported {train:.4} | heldout supported {heldout:.4} | heldout mean_f1 {f1:.4} (baselines: supported 0.202, retrieval 0.844)"
        );
    }
    /// SYNTHETIC — the ridge face must keep the winning sentence's coordinates, exactly as the
    /// string face keeps its text.
    #[test]
    fn answer_scored_span_slices_back_to_the_answer() {
        let mut store = MemoryStore::from_records(Vec::new());
        let policy = crate::memory::MemOpsPolicy::default();
        for (id, text) in [
            "Alice lives in Berlin. Bob rides a bike. Berlin is cold.",
            "Carol deploys the invoice pipeline on Fridays.",
        ]
        .iter()
        .enumerate()
        {
            store.ingest(
                crate::memory::MemoryRecord::from_text(id, 1, id, None, false, *text),
                &policy,
            );
        }
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            "Where does Alice live?",
            1,
            5,
            &crate::memory::FusionModel::default(),
        );
        // Fit a model that prefers the gold-shaped feature vector, so the read is deterministic.
        let samples: Vec<[f64; 6]> = (0..10)
            .map(|i| {
                if i % 2 == 0 {
                    [0.8, 0.9, 0.2, 5.0, 0.0, 0.8]
                } else {
                    [0.1, 0.2, 0.6, 0.4, 1.0, 0.0]
                }
            })
            .collect();
        let targets: Vec<f64> = (0..10)
            .map(|i| if i % 2 == 0 { 1.0 } else { 0.0 })
            .collect();
        let model = SpanRidge::fit(&samples, &targets, 1.0);

        let plain = answer_scored("Where does Alice live?", &hits, &store, &model);
        let span = answer_scored_span("Where does Alice live?", &hits, &store, &model);
        if let (Some(plain), Some(span)) = (plain.clone(), span.clone()) {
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
        } else {
            // Honest abstention: both faces must abstain together, never one without the other.
            assert!(span.is_none() && plain.is_none());
        }
    }
}

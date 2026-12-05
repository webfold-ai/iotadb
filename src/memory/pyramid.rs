//! Pyramid summaries — reversible extractive zoom levels over memory records.
//!
//! Steal shape: strongdm "pyramid summaries" (`fold/docs/plans/03-agentic-harness-consolidation.md`,
//! Arc A). Every record collapses to nested views at 2/4/8/16/32 terms. The lift is a fixed type
//! choice: term frequency within the record, tie-broken by first occurrence, rendered in text
//! order. No LLM, no gradient (`FACE-2`). Level views are nested by construction — the k-view is
//! a subset of the 2k-view — so `expand` is strictly additive and `collapse` is the exact inverse
//! restriction.
//!
//! The harness pattern the module enables is survey-then-expand: rank a large store at the
//! coarsest view (cheap, low context displacement), then expand only the interesting records to
//! full text for the final read.

use wirefold::Table;

/// The zoom levels, ascending. Each level's term count.
pub const LEVELS: [usize; 5] = [2, 4, 8, 16, 32];

/// One record's pyramid: the scored terms in text order, plus the priority order that defines
/// every zoom level.
#[derive(Clone, Debug, Default)]
pub struct Pyramid {
    /// The finest view's terms, in text order.
    terms: Vec<String>,
    /// Indices into `terms` in score-priority order (best term first). `view(k)` keeps the first
    /// `k` entries; rendering re-walks `terms`.
    order: Vec<usize>,
}

impl Pyramid {
    /// Build the pyramid for one text in a single pass over its tokens.
    #[must_use]
    pub fn build(text: &str) -> Self {
        let tokens = crate::lex_bm25::lex_bm25_tokenize(text);
        let mut tf: Table<String, i64> = Table::with_capacity(tokens.len() * 2);
        let mut first_pos: Table<String, usize> = Table::with_capacity(tokens.len() * 2);
        let mut distinct: Vec<String> = Vec::new();
        for (position, token) in tokens.iter().enumerate() {
            if tf.count(token) == 0 {
                distinct.push(token.clone());
                first_pos.put(token.clone(), position);
            }
            tf.add(token.clone(), 1);
        }
        let mut scored: Vec<(String, i64, usize)> = distinct
            .into_iter()
            .map(|term| {
                let count = tf.count(&term);
                let position = first_pos.get(&term).copied().unwrap_or(usize::MAX);
                (term, count, position)
            })
            .collect();
        // Priority order: frequency, then earliness, then lexicographic for determinism.
        scored.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| a.2.cmp(&b.2))
                .then_with(|| a.0.cmp(&b.0))
        });
        let finest = LEVELS[LEVELS.len() - 1];
        scored.truncate(finest);
        // Terms render in text order; the priority ranking indexes into them.
        let mut by_position: Vec<(String, i64, usize)> = scored.clone();
        by_position.sort_by_key(|(_, _, position)| *position);
        let mut index: Table<String, usize> = Table::with_capacity(by_position.len() * 2);
        for (i, (term, _, _)) in by_position.iter().enumerate() {
            index.put(term.clone(), i);
        }
        let terms: Vec<String> = by_position.into_iter().map(|(term, _, _)| term).collect();
        let order = scored
            .iter()
            .filter_map(|(term, _, _)| index.get(term).copied())
            .collect();
        Self { terms, order }
    }

    /// The view at `words` terms: the top-priority `words` terms, in text order. Views are
    /// nested — `view(2)` is a subsequence of `view(4)`.
    #[must_use]
    pub fn view(&self, words: usize) -> String {
        let count = words.min(self.order.len());
        let mut kept: Table<&str, bool> = Table::with_capacity(count * 2);
        for &term_index in &self.order[..count] {
            kept.mark(self.terms[term_index].as_str());
        }
        let mut view = Vec::with_capacity(count);
        for term in &self.terms {
            if kept.has(&term.as_str()) {
                view.push(term.as_str());
            }
        }
        view.join(" ")
    }

    /// The terms `to` adds over `from` (the expand delta), in priority order. Both clamp to the
    /// finest level.
    #[must_use]
    pub fn expand_delta(&self, from: usize, to: usize) -> Vec<&str> {
        let start = from.min(self.order.len());
        let end = to.max(from).min(self.order.len());
        self.order[start..end]
            .iter()
            .map(|&term_index| self.terms[term_index].as_str())
            .collect()
    }

    /// Number of terms in the finest view.
    #[must_use]
    pub fn len(&self) -> usize {
        self.terms.len()
    }

    /// Whether the pyramid is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }
}

/// Per-record pyramids over a memory store, plus postings over the coarsest survey view so a
/// caller can rank the whole store at 2-term resolution without touching full text.
pub struct PyramidStore {
    pyramids: Vec<Pyramid>,
    /// Survey postings: survey-view term → record ids. ADD-only, same law as `MemoryStore`.
    survey: Table<String, Vec<usize>>,
    /// The survey level actually indexed.
    pub survey_level: usize,
}

impl Default for PyramidStore {
    fn default() -> Self {
        // Level-2 views are for display/enumeration; with all-tie frequencies they degenerate to
        // sentence prefixes, so the *survey index* defaults to the wider level-8 view — still
        // ~8 terms per record against full text.
        Self::new(8)
    }
}

impl PyramidStore {
    /// Build a store whose survey postings index the `survey_level`-term view (default: 2).
    #[must_use]
    pub fn new(survey_level: usize) -> Self {
        Self {
            pyramids: Vec::new(),
            survey: Table::with_capacity(64),
            survey_level: survey_level.max(1),
        }
    }

    /// Build from record texts, surveying at the level-8 view.
    #[must_use]
    pub fn from_texts<'a>(texts: impl IntoIterator<Item = &'a str>) -> Self {
        let mut store = Self::new(LEVELS[2]);
        for text in texts {
            store.add(text);
        }
        store
    }

    /// Append one record's pyramid and its survey postings.
    pub fn add(&mut self, text: &str) {
        let id = self.pyramids.len();
        let pyramid = Pyramid::build(text);
        let survey_view = pyramid.view(self.survey_level);
        for term in survey_view.split(' ').filter(|term| !term.is_empty()) {
            self.survey.push(term.to_string(), id);
        }
        self.pyramids.push(pyramid);
    }

    /// The stored pyramid for a record id.
    #[must_use]
    pub fn pyramid(&self, id: usize) -> Option<&Pyramid> {
        self.pyramids.get(id)
    }

    /// The view string for a record at `words` terms.
    #[must_use]
    pub fn view(&self, id: usize, words: usize) -> Option<String> {
        self.pyramids.get(id).map(|pyramid| pyramid.view(words))
    }

    /// Number of records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pyramids.len()
    }

    /// Whether the store is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pyramids.is_empty()
    }

    /// Survey: rank records by query-term overlap with the indexed survey view. Returns
    /// `(id, overlap)` sorted by descending overlap then id. This is candidate generation for the
    /// survey-then-expand flow, not a final ranking.
    #[must_use]
    pub fn survey(&self, query: &str, limit: usize) -> Vec<(usize, i64)> {
        let tokens = crate::lex_bm25::lex_bm25_tokenize(query);
        let mut scores: Table<usize, i64> = Table::with_capacity(64);
        for token in &tokens {
            for &id in self.survey.neighbors(token) {
                scores.add(id, 1);
            }
        }
        let mut hits: Vec<(usize, i64)> = scores.iter().map(|(id, score)| (*id, *score)).collect();
        hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        hits.truncate(limit);
        hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "Alice works at Acme Corp in Berlin. Alice leads the payments team. \
                        The payments team ships the invoice pipeline. Berlin hosts the Acme office.";

    #[test]
    fn views_are_nested() {
        let pyramid = Pyramid::build(TEXT);
        let two = pyramid.view(2);
        let four = pyramid.view(4);
        let eight = pyramid.view(8);
        for term in two.split(' ') {
            assert!(
                four.contains(term),
                "level-2 term {term} missing from level-4 view"
            );
        }
        for term in four.split(' ') {
            assert!(
                eight.contains(term),
                "level-4 term {term} missing from level-8 view"
            );
        }
    }

    #[test]
    fn view_respects_word_count() {
        let pyramid = Pyramid::build(TEXT);
        assert_eq!(pyramid.view(2).split(' ').count(), 2);
        assert_eq!(pyramid.view(4).split(' ').count(), 4);
        // Requesting beyond the finest level clamps.
        assert!(pyramid.view(10_000).split(' ').count() <= LEVELS[LEVELS.len() - 1]);
    }

    #[test]
    fn expand_delta_is_additive() {
        let pyramid = Pyramid::build(TEXT);
        let two: Vec<String> = pyramid.view(2).split(' ').map(String::from).collect();
        let four: Vec<String> = pyramid.view(4).split(' ').map(String::from).collect();
        let delta: Vec<String> = pyramid
            .expand_delta(2, 4)
            .into_iter()
            .map(String::from)
            .collect();
        let mut combined = two;
        combined.extend(delta);
        let mut a = combined;
        let mut b = four;
        a.sort();
        b.sort();
        assert_eq!(a, b, "expand_delta(2,4) plus view(2) must equal view(4)");
    }

    #[test]
    fn frequent_terms_rank_first() {
        let pyramid = Pyramid::build(TEXT);
        let two = pyramid.view(2);
        // "alice", "payments", and "acme" are the most frequent content terms in TEXT.
        assert!(
            two.contains("alice") || two.contains("payments") || two.contains("acme"),
            "top-frequency term missing from level-2 view: {two}"
        );
    }

    #[test]
    fn store_surveys_and_expands() {
        let mut store = PyramidStore::default();
        store.add("Bob fixes the bug tracker nightly.");
        store.add("Carol deploys the invoice pipeline on Fridays.");
        store.add("Dave audits the payments ledger quarterly.");
        let hits = store.survey("invoice pipeline", 3);
        assert_eq!(
            hits.first().map(|(id, _)| *id),
            Some(1),
            "survey must rank the invoice record first"
        );
        let full = store.view(1, 32).expect("record 1 exists");
        assert!(
            full.contains("carol") || full.contains("deploys"),
            "expanded view carries content: {full}"
        );
    }

    #[test]
    fn empty_text_is_safe() {
        let pyramid = Pyramid::build("");
        assert!(pyramid.is_empty());
        assert_eq!(pyramid.view(4), "");
        let mut store = PyramidStore::default();
        store.add("");
        assert!(store.survey("anything", 5).is_empty());
    }
}

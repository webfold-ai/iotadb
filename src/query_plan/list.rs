//! Posting lists as the planner sees them, the source they come from, and the document set.
//!
//! SeekStorm's `PostingListObject`: a term's postings with its idf and a score bound.

use wirefold::Table;

use super::score::bound_q;
use crate::lex_bm25::Bm25Searcher;

/// What the executor needs from an index. Implemented for [`Bm25Searcher`].
///
/// A shard is a `PostingSource` over a disjoint set of documents. The corpus statistics every shard
/// must agree on (`n_docs`, `total_tokens`, and a term's postings count) are all sums, so they merge
/// exactly.
pub trait PostingSource {
    fn n_docs(&self) -> usize;
    /// Total tokens across the documents: with `n_docs`, the `avgdl` BM25 divides by.
    fn total_tokens(&self) -> u64;
    /// `(doc_id, tf)` sorted by doc id ascending.
    fn postings(&self, term: &str) -> Vec<(u64, u32)>;
    /// The length the BM25 denominator uses for `doc`.
    fn effective_doc_len(&self, doc: u64) -> f32;
}

impl PostingSource for Bm25Searcher<'_> {
    fn n_docs(&self) -> usize {
        Bm25Searcher::n_docs(self)
    }
    fn total_tokens(&self) -> u64 {
        Bm25Searcher::total_tokens(self)
    }
    fn postings(&self, term: &str) -> Vec<(u64, u32)> {
        self.merged_postings(term)
    }
    fn effective_doc_len(&self, doc: u64) -> f32 {
        Bm25Searcher::effective_doc_len(self, doc)
    }
}

/// A score no BM25 posting with term frequency `<= max_tf` can exceed. `tf_norm` falls as the
/// document gets longer, so a zero length bounds every posting; the margin dwarfs f32 rounding.
/// Loose, never tight.
pub(super) fn score_bound(idf: f32, max_tf: u32, avgdl: f32) -> f32 {
    let tfn = bm25::tf_norm(
        max_tf as f32,
        0.0_f32,
        avgdl.max(f32::MIN_POSITIVE),
        bm25::Params::default(),
    );
    if tfn.is_finite() && idf.is_finite() {
        idf * tfn * 1.001 + 1e-6
    } else {
        f32::INFINITY
    }
}

/// One positive term, loaded for one shard, with the corpus-wide idf.
pub(super) struct List {
    pub(super) post: Vec<(u64, u32)>,
    pub(super) idf: f32,
    /// A fixed-point, even bound on any posting's score: SeekStorm's `max_list_score`.
    pub(super) ub: i64,
}

impl List {
    pub(super) fn new(post: Vec<(u64, u32)>, idf: f32, avgdl: f32) -> Self {
        let max_tf = post.iter().map(|p| p.1).max().unwrap_or(0);
        let ub = bound_q(score_bound(idf, max_tf, avgdl));
        Self { post, idf, ub }
    }
}

pub(super) fn tf_of(post: &[(u64, u32)], doc: u64) -> Option<u32> {
    post.binary_search_by_key(&doc, |(d, _)| *d)
        .ok()
        .map(|i| post[i].1)
}

/// A set of document ids: the set merge face of the `Table`.
#[derive(Default)]
pub(super) struct DocSet(Table<u64, ()>);

impl DocSet {
    pub(super) fn has(&self, doc: u64) -> bool {
        self.0.get(&doc).is_some()
    }
}

impl FromIterator<u64> for DocSet {
    fn from_iter<I: IntoIterator<Item = u64>>(iter: I) -> Self {
        let mut t = Table::new();
        for d in iter {
            t.put(d, ());
        }
        DocSet(t)
    }
}

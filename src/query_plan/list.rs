//! Posting lists as the planner sees them, and the source they come from.

use wirefold::Table;

use crate::lex_bm25::Bm25Searcher;

/// What the executor needs from an index. Implemented for [`Bm25Searcher`].
pub trait PostingSource {
    fn n_docs(&self) -> usize;
    fn avg_doc_len(&self) -> f32;
    /// `(doc_id, tf)` sorted by doc id ascending.
    fn postings(&self, term: &str) -> Vec<(u64, u32)>;
    /// The length the BM25 denominator uses for `doc`.
    fn effective_doc_len(&self, doc: u64) -> f32;
}

impl PostingSource for Bm25Searcher<'_> {
    fn n_docs(&self) -> usize {
        Bm25Searcher::n_docs(self)
    }
    fn avg_doc_len(&self) -> f32 {
        Bm25Searcher::avg_doc_len(self)
    }
    fn postings(&self, term: &str) -> Vec<(u64, u32)> {
        self.merged_postings(term)
    }
    fn effective_doc_len(&self, doc: u64) -> f32 {
        Bm25Searcher::effective_doc_len(self, doc)
    }
}

/// Postings per block. SeekStorm blocks by doc-id range (65,536); iotadb doc ids are `u64`, so a block is a
/// run of postings, which keeps every block the same cost to skip.
pub(super) const BLOCK: usize = 128;

/// A run of consecutive postings and a score bound for all of them: SeekStorm's `BlockObjectIndex`
/// (`max_block_score`, the doc range the block covers).
#[derive(Clone, Copy, Debug)]
pub(super) struct Block {
    pub(super) first: u64,
    pub(super) last: u64,
    /// No posting in this block can score more than this for this query.
    pub(super) bound: f32,
}

/// A score no BM25 posting with term frequency `<= max_tf` can exceed. `tf_norm` falls as the document
/// gets longer, so a zero length bounds every posting; the margin dwarfs f32 rounding. Loose, never tight.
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

/// One positive term, loaded: its postings, split into blocks with a bound each, and the list-wide bound.
pub(super) struct List {
    pub(super) term: String,
    pub(super) post: Vec<(u64, u32)>,
    pub(super) idf: f32,
    /// The largest block bound: a bound for any posting of the list (SeekStorm's `max_list_score`).
    pub(super) ub: f32,
    pub(super) blocks: Vec<Block>,
}

impl List {
    /// Loads a list: blocks of [`BLOCK`] postings, each bounded by its own largest `tf`.
    pub(super) fn new(term: String, post: Vec<(u64, u32)>, n_docs: f32, avgdl: f32) -> Self {
        let idf = bm25::idf(post.len() as f32, n_docs).max(0.0);
        let blocks: Vec<Block> = post
            .chunks(BLOCK)
            .map(|c| Block {
                first: c[0].0,
                last: c[c.len() - 1].0,
                bound: score_bound(idf, c.iter().map(|p| p.1).max().unwrap_or(0), avgdl),
            })
            .collect();
        let ub = blocks.iter().map(|b| b.bound).fold(0.0f32, f32::max);
        Self {
            term,
            post,
            idf,
            ub,
            blocks,
        }
    }

    /// The bound that applies to `doc`, and the last doc id up to which that same bound holds. A doc inside
    /// a block gets the block's bound until the block ends; a doc in a gap, or past the end, gets 0.
    pub(super) fn cover(&self, doc: u64) -> (f32, u64) {
        let i = self.blocks.partition_point(|b| b.last < doc);
        match self.blocks.get(i) {
            None => (0.0, u64::MAX),
            Some(b) if b.first <= doc => (b.bound, b.last),
            Some(b) => (0.0, b.first - 1),
        }
    }
}

pub(super) fn tf_of(post: &[(u64, u32)], doc: u64) -> Option<u32> {
    post.binary_search_by_key(&doc, |(d, _)| *d)
        .ok()
        .map(|i| post[i].1)
}

/// A set of document ids: the set merge face of the `Table` (key with no value).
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

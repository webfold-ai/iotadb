//! `iotadb::query_plan` — a query parser, planner and pruned executor over the BM25 lexical face.
//!
//! [`Bm25Searcher::search`](crate::lex_bm25::Bm25Searcher::search) scores every posting of every
//! term and sorts the lot. This module puts a plan in front of it:
//!
//! 1. **Parse** the operators a search box carries: `+term` must match, `-term` must not,
//!    `"a b"` a phrase, a bare term follows the default (any, or all).
//! 2. **Plan** from the document frequencies, which the postings give for free: which terms
//!    drive, in what order, and whether the top-k can be pruned.
//! 3. **Execute** with the cheapest correct algorithm:
//!    - *intersection* (every term required): the rarest list drives and the others are probed,
//!      so the cost follows the shortest list, not the sum;
//!    - *union* (any term), top-k: **MaxScore**. Terms are ordered by their score upper bound; once the
//!      k-th best score exceeds the summed bound of the weakest terms, documents that only
//!      those terms match cannot enter the top-k and are never scored;
//!    - *mixed* (`+a b -c`): the required terms drive, optional terms add score, excluded
//!      documents are dropped;
//!    - *count only*: document ids are merged with no scoring.
//! 4. **Relax** when a default all-terms query comes back short: rerun as any-term and say so
//!    (the report says `relaxed`). Terms the user marked `+` are never relaxed.
//!
//! The design (operator query types, strategy chosen by query shape and result type, the
//! intersection-to-union fallback, MaxScore pruning) follows what SeekStorm's `search.rs` does
//! (Apache-2.0, <https://github.com/SeekStorm/SeekStorm>). The code here is written from the
//! algorithms, not copied from it.
//!
//! # Exactness
//!
//! Pruning never changes the answer. The top-k, the scores (bit for bit) and the order, including ties
//! (higher score, then lower doc id), are those of the exhaustive scorer. Tests compare the two
//! over generated corpora. A candidate's final score is summed in the same term order the exhaustive scorer
//! uses, and the upper bounds carry a margin larger than f32 rounding, so a bound can only be too
//! loose, never too tight.
//!
//! # What it does not do
//!
//! - **Phrases are not verified.** The `LXS3` segment has no positions. A phrase's terms are
//!   all required (a superset of the true phrase matches) and the report says
//!   `phrase_unverified`, so a caller is never told a phrase matched when only its words did.
//! - Counting is exact for the strategies that enumerate candidates; `Topk` alone does not count.
//! - No stemming, stopwords, typo tolerance or field filters; those are gaps listed in the
//!   iotadb/SeekStorm comparison.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultType {
    /// The k best, no count.
    Topk,
    /// The number of matches, no hits.
    Count,
    /// Both. The count is exact.
    TopkCount,
}

/// Options for [`execute`].
#[derive(Clone, Copy, Debug)]
pub struct PlanOptions {
    pub k: usize,
    pub result_type: ResultType,
    /// Rerun an implicit all-terms query as any-term when it returns fewer than `k`.
    pub relax_if_short: bool,
}

impl Default for PlanOptions {
    fn default() -> Self {
        Self {
            k: 10,
            result_type: ResultType::Topk,
            relax_if_short: false,
        }
    }
}

/// The algorithm the plan chose.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    /// Nothing can match (no positive term, or a required term has no postings).
    Empty,
    /// One positive term: its list, scored directly.
    SingleTerm,
    /// All positive terms required: rarest list drives, others are probed.
    Intersection,
    /// Any positive term, top-k: MaxScore pruning.
    UnionMaxScore,
    /// Any positive term, every candidate scored (count wanted, or k covers the union).
    UnionExhaustive,
    /// Required terms drive; optional terms add score.
    Boolean,
}

/// What the executor did, so a result can be explained and a regression measured.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub strategy: Strategy,
    /// The implicit all-terms query was short and was rerun as any-term.
    pub relaxed: bool,
    /// A phrase clause was answered as "all its terms", because positions are not stored.
    pub phrase_unverified: bool,
    /// Each distinct positive term and its document frequency, in the order scored.
    pub terms: Vec<(String, usize)>,
    /// Posting entries the scorer was asked to score.
    pub postings_scored: usize,
    /// Posting entries of the positive terms (what an exhaustive scorer would score).
    pub postings_total: usize,
    pub notes: Vec<String>,
}

/// The answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    /// `(doc_id, score)`, best first; ties by doc id ascending. Empty for `Count`.
    pub hits: Vec<(u64, f32)>,
    /// Present for `Count` and `TopkCount`.
    pub count: Option<usize>,
    pub report: Report,
}

mod exec;
mod list;
mod parse;
#[cfg(test)]
mod tests;
mod topk;

pub use exec::{execute, search};
pub use list::PostingSource;
pub use parse::{parse, Clause, Occur, ParsedQuery};

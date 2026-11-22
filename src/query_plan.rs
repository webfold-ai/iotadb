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

use std::cmp::{Ordering, Reverse};
#[cfg(test)]
use std::collections::HashMap;
use std::collections::{BinaryHeap, HashSet};

use crate::lex_bm25::{bm25_term_score, lex_bm25_tokenize, Bm25Searcher};

/// What a clause requires of a document.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Occur {
    /// `+term`, a phrase, or a bare term under an all-terms default.
    Must,
    /// A bare term under an any-term default: adds score, not required if there is a `Must`.
    Should,
    /// `-term`: a document containing it is excluded.
    MustNot,
}

/// One parsed clause: a term, or the terms of a phrase.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clause {
    pub terms: Vec<String>,
    pub phrase: bool,
    pub occur: Occur,
    /// The user wrote the operator (`+`, `-`, quotes). An implicit `Must` may be relaxed; an
    /// explicit one may not.
    pub explicit: bool,
}

/// A parsed query.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ParsedQuery {
    pub clauses: Vec<Clause>,
}

/// Parses `q`. Bare terms take `default` (`Should` for any-term, `Must` for all-terms).
///
/// `+` and `-` are operators only at the start of a word, so `foo-bar` is one word, tokenised
/// as `foo` and `bar`. A quote with no closing quote runs to the end. A word that tokenises to
/// nothing (punctuation, one-letter tokens) is dropped.
#[must_use]
pub fn parse(q: &str, default: Occur) -> ParsedQuery {
    let default = if default == Occur::MustNot {
        Occur::Should
    } else {
        default
    };
    let chars: Vec<char> = q.chars().collect();
    let mut i = 0;
    let mut clauses: Vec<Clause> = Vec::new();
    let mut push = |terms: Vec<String>, phrase: bool, occur: Occur, explicit: bool| {
        let mut seen: HashSet<String> = HashSet::new();
        let terms: Vec<String> = terms
            .into_iter()
            .filter(|t| seen.insert(t.clone()))
            .collect();
        match terms.len() {
            0 => {}
            1 => {
                let t = terms.into_iter().next().unwrap_or_default();
                if !clauses
                    .iter()
                    .any(|c| !c.phrase && c.terms == [t.clone()] && c.occur == occur)
                {
                    clauses.push(Clause {
                        terms: vec![t],
                        phrase: false,
                        occur,
                        explicit,
                    });
                }
            }
            _ if phrase => clauses.push(Clause {
                terms,
                phrase: true,
                occur,
                explicit: true,
            }),
            _ => {
                for t in terms {
                    if !clauses
                        .iter()
                        .any(|c| !c.phrase && c.terms == [t.clone()] && c.occur == occur)
                    {
                        clauses.push(Clause {
                            terms: vec![t],
                            phrase: false,
                            occur,
                            explicit,
                        });
                    }
                }
            }
        }
    };
    while i < chars.len() {
        if chars[i].is_whitespace() {
            i += 1;
            continue;
        }
        let (occur, explicit) = match chars[i] {
            '+' => {
                i += 1;
                (Occur::Must, true)
            }
            '-' => {
                i += 1;
                (Occur::MustNot, true)
            }
            _ => (default, false),
        };
        if i < chars.len() && chars[i] == '"' {
            i += 1;
            let start = i;
            while i < chars.len() && chars[i] != '"' {
                i += 1;
            }
            let text: String = chars[start..i].iter().collect();
            if i < chars.len() {
                i += 1;
            }
            // A phrase of several terms requires all of them, whatever the default.
            let occur = if occur == Occur::Should {
                Occur::Must
            } else {
                occur
            };
            push(lex_bm25_tokenize(&text), true, occur, explicit);
        } else {
            let start = i;
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            push(lex_bm25_tokenize(&word), false, occur, explicit);
        }
    }
    ParsedQuery { clauses }
}

/// What the caller wants back.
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

/// One positive term, loaded.
struct List {
    term: String,
    post: Vec<(u64, u32)>,
    idf: f32,
    /// A score upper bound for any posting of this list. Loose, never tight.
    ub: f32,
}

fn tf_of(post: &[(u64, u32)], doc: u64) -> Option<u32> {
    post.binary_search_by_key(&doc, |(d, _)| *d)
        .ok()
        .map(|i| post[i].1)
}

/// A candidate in the top-k heap. `Greater` is better: higher score, then lower doc id.
#[derive(Clone, Copy, Debug)]
struct Ranked {
    score: f32,
    doc: u64,
}

impl PartialEq for Ranked {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for Ranked {}
impl PartialOrd for Ranked {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Ranked {
    fn cmp(&self, o: &Self) -> Ordering {
        self.score.total_cmp(&o.score).then(o.doc.cmp(&self.doc))
    }
}

struct TopK {
    k: usize,
    heap: BinaryHeap<Reverse<Ranked>>,
}

impl TopK {
    fn new(k: usize) -> Self {
        Self {
            k,
            heap: BinaryHeap::with_capacity(k.min(4096) + 1),
        }
    }
    /// The score a candidate must beat or tie to matter, once the heap is full.
    fn threshold(&self) -> Option<f32> {
        (self.k > 0 && self.heap.len() >= self.k)
            .then(|| self.heap.peek().map_or(f32::MIN, |r| r.0.score))
    }
    fn offer(&mut self, doc: u64, score: f32) {
        if self.k == 0 {
            return;
        }
        let r = Ranked { score, doc };
        if self.heap.len() < self.k {
            self.heap.push(Reverse(r));
        } else if self.heap.peek().is_some_and(|w| r > w.0) {
            self.heap.pop();
            self.heap.push(Reverse(r));
        }
    }
    fn into_sorted(self) -> Vec<(u64, f32)> {
        let mut v: Vec<Ranked> = self.heap.into_iter().map(|r| r.0).collect();
        v.sort_by(|a, b| b.cmp(a));
        v.into_iter().map(|r| (r.doc, r.score)).collect()
    }
}

/// Parses `q` and executes it. `default_all` makes bare terms required.
pub fn search<P: PostingSource>(
    src: &P,
    q: &str,
    default_all: bool,
    opts: &PlanOptions,
) -> Planned {
    let parsed = parse(
        q,
        if default_all {
            Occur::Must
        } else {
            Occur::Should
        },
    );
    execute(src, &parsed, opts)
}

/// Plans and runs a parsed query.
pub fn execute<P: PostingSource>(src: &P, q: &ParsedQuery, opts: &PlanOptions) -> Planned {
    let first = run(src, q, opts, false);
    let implicit_all = q
        .clauses
        .iter()
        .filter(|c| c.occur == Occur::Must)
        .all(|c| !c.explicit)
        && q.clauses.iter().filter(|c| c.occur == Occur::Must).count() > 1;
    let short = match opts.result_type {
        ResultType::Count => false,
        _ => first.hits.len() < opts.k,
    };
    if opts.relax_if_short && implicit_all && short {
        let mut second = run(src, q, opts, true);
        second.report.relaxed = true;
        second
            .report
            .notes
            .push("all-terms query returned fewer than k; reran as any-term".into());
        return second;
    }
    first
}

fn run<P: PostingSource>(src: &P, q: &ParsedQuery, opts: &PlanOptions, relax: bool) -> Planned {
    let mut notes: Vec<String> = Vec::new();
    let mut phrase_unverified = false;
    let mut must: Vec<String> = Vec::new();
    let mut should: Vec<String> = Vec::new();
    let mut must_not: Vec<String> = Vec::new();
    let add = |v: &mut Vec<String>, t: &String| {
        if !v.contains(t) {
            v.push(t.clone());
        }
    };
    for c in &q.clauses {
        if c.phrase {
            phrase_unverified = true;
        }
        for t in &c.terms {
            match c.occur {
                // Relaxing turns implicit required terms into optional ones.
                Occur::Must if relax && !c.explicit => add(&mut should, t),
                Occur::Must => add(&mut must, t),
                Occur::Should => add(&mut should, t),
                Occur::MustNot => add(&mut must_not, t),
            }
        }
    }
    // A term that is both required and excluded excludes.
    must.retain(|t| !must_not.contains(t));
    should.retain(|t| !must_not.contains(t) && !must.contains(t));
    if phrase_unverified {
        notes.push(
            "phrase terms are all required; word order is not checked (no positions stored)".into(),
        );
    }

    let mut report = Report {
        strategy: Strategy::Empty,
        relaxed: false,
        phrase_unverified,
        terms: Vec::new(),
        postings_scored: 0,
        postings_total: 0,
        notes,
    };
    let empty = |mut report: Report, why: &str, ty: ResultType| {
        report.notes.push(why.into());
        Planned {
            hits: Vec::new(),
            count: (ty != ResultType::Topk).then_some(0),
            report,
        }
    };
    if must.is_empty() && should.is_empty() {
        return empty(report, "no positive term to match", opts.result_type);
    }

    let n = src.n_docs().max(1) as f32;
    let avgdl = src.avg_doc_len();
    let load = |term: &String| -> List {
        let post = src.postings(term);
        let idf = bm25::idf(post.len() as f32, n).max(0.0);
        let max_tf = post.iter().map(|(_, tf)| *tf).max().unwrap_or(0) as f32;
        // tf_norm falls as the document gets longer, so a zero length bounds every posting;
        // the margin dwarfs f32 rounding.
        let tfn = bm25::tf_norm(
            max_tf,
            0.0_f32,
            avgdl.max(f32::MIN_POSITIVE),
            bm25::Params::default(),
        );
        let ub = if tfn.is_finite() && idf.is_finite() {
            idf * tfn * 1.001 + 1e-6
        } else {
            f32::INFINITY
        };
        List {
            term: term.clone(),
            post,
            idf,
            ub,
        }
    };
    let must_lists: Vec<List> = must.iter().map(load).collect();
    let should_lists: Vec<List> = should.iter().map(load).collect();
    let excluded: HashSet<u64> = must_not
        .iter()
        .flat_map(|t| src.postings(t).into_iter().map(|(d, _)| d))
        .collect();

    report.postings_total = must_lists
        .iter()
        .chain(&should_lists)
        .map(|l| l.post.len())
        .sum();
    let ty = opts.result_type;
    let score_one = |l: &List, doc: u64, tf: u32, scored: &mut usize| -> f32 {
        *scored += 1;
        bm25_term_score(tf as f32, src.effective_doc_len(doc), avgdl, l.idf)
    };

    // A required term with no postings: nothing can match.
    if must_lists.iter().any(|l| l.post.is_empty()) {
        report.terms = must_lists
            .iter()
            .chain(&should_lists)
            .map(|l| (l.term.clone(), l.post.len()))
            .collect();
        return empty(report, "a required term has no postings", ty);
    }

    let mut scored = 0usize;
    let (hits, count): (Vec<(u64, f32)>, Option<usize>);

    if !must_lists.is_empty() {
        // Required terms drive: rarest first, the rest probed.
        let mut order: Vec<usize> = (0..must_lists.len()).collect();
        order.sort_by_key(|&i| must_lists[i].post.len());
        let driver = &must_lists[order[0]];
        report.strategy = if should_lists.is_empty() && must_lists.len() == 1 {
            Strategy::SingleTerm
        } else if should_lists.is_empty() {
            Strategy::Intersection
        } else {
            Strategy::Boolean
        };
        let want_hits = ty != ResultType::Count;
        let mut top = TopK::new(if want_hits { opts.k } else { 0 });
        let mut matched = 0usize;
        'docs: for &(doc, _) in &driver.post {
            if excluded.contains(&doc) {
                continue;
            }
            for &i in order.iter().skip(1) {
                if tf_of(&must_lists[i].post, doc).is_none() {
                    continue 'docs;
                }
            }
            matched += 1;
            if !want_hits {
                continue;
            }
            // Canonical order: required terms in query order, then optional terms.
            let mut s = 0.0f32;
            let mut first = true;
            for l in must_lists.iter().chain(&should_lists) {
                if let Some(tf) = tf_of(&l.post, doc) {
                    let v = score_one(l, doc, tf, &mut scored);
                    if first {
                        s = v;
                        first = false;
                    } else {
                        s += v;
                    }
                }
            }
            top.offer(doc, s);
        }
        hits = if want_hits {
            top.into_sorted()
        } else {
            Vec::new()
        };
        count = (ty != ResultType::Topk).then_some(matched);
    } else {
        // Optional terms only: a union.
        let lists = &should_lists;
        if lists.len() == 1 {
            report.strategy = Strategy::SingleTerm;
        } else {
            report.strategy = Strategy::UnionExhaustive;
        }
        let union_count = || -> usize {
            let mut ids: Vec<u64> = lists
                .iter()
                .flat_map(|l| l.post.iter().map(|(d, _)| *d))
                .filter(|d| !excluded.contains(d))
                .collect();
            ids.sort_unstable();
            ids.dedup();
            ids.len()
        };
        match ty {
            ResultType::Count => {
                hits = Vec::new();
                count = Some(union_count());
            }
            _ => {
                let k = opts.k;
                let prune = lists.len() > 1 && k > 0;
                if prune {
                    report.strategy = Strategy::UnionMaxScore;
                    hits = max_score(src, lists, &excluded, k, avgdl, &mut scored);
                } else {
                    let mut top = TopK::new(k);
                    if lists.len() == 1 {
                        for &(doc, tf) in &lists[0].post {
                            if !excluded.contains(&doc) {
                                top.offer(doc, score_one(&lists[0], doc, tf, &mut scored));
                            }
                        }
                    }
                    hits = top.into_sorted();
                }
                count = (ty == ResultType::TopkCount).then(union_count);
            }
        }
    }
    report.postings_scored = scored;
    report.terms = must_lists
        .iter()
        .chain(&should_lists)
        .map(|l| (l.term.clone(), l.post.len()))
        .collect();
    Planned {
        hits,
        count,
        report,
    }
}

/// MaxScore top-k over a union of lists. Exact: see the module doc.
///
/// Lists are ordered by upper bound. The weakest prefix whose summed bound is below the current
/// k-th score is *non-essential*: a document found only there cannot reach the top-k. Candidates
/// come from the essential lists; non-essential lists are probed only for candidates whose
/// essential score plus the non-essential bound could still reach the threshold.
fn max_score<P: PostingSource>(
    src: &P,
    lists: &[List],
    excluded: &HashSet<u64>,
    k: usize,
    avgdl: f32,
    scored: &mut usize,
) -> Vec<(u64, f32)> {
    // Process in ascending bound order; keep the canonical index for the final sum.
    let mut by_ub: Vec<usize> = (0..lists.len()).collect();
    by_ub.sort_by(|&a, &b| lists[a].ub.total_cmp(&lists[b].ub));
    let mut prefix: Vec<f32> = Vec::with_capacity(lists.len());
    let mut acc = 0.0f32;
    for &i in &by_ub {
        acc += lists[i].ub;
        prefix.push(acc);
    }
    let mut cursors = vec![0usize; lists.len()];
    let mut top = TopK::new(k);
    // Number of non-essential lists (the first `ne` of `by_ub`).
    let essential_start = |theta: Option<f32>| -> usize {
        match theta {
            None => 0,
            Some(t) => prefix.iter().take_while(|&&p| p < t).count(),
        }
    };
    let mut ne = essential_start(top.threshold());
    loop {
        // The next candidate: the smallest doc id among the essential lists' cursors.
        let mut doc = u64::MAX;
        for &li in &by_ub[ne..] {
            if let Some(&(d, _)) = lists[li].post.get(cursors[li]) {
                doc = doc.min(d);
            }
        }
        if doc == u64::MAX {
            break;
        }
        // Essential contributions, and advance their cursors past `doc`.
        let mut contrib: Vec<Option<f32>> = vec![None; lists.len()];
        let mut ess_sum = 0.0f32;
        for &li in &by_ub[ne..] {
            if let Some(&(d, tf)) = lists[li].post.get(cursors[li]) {
                if d == doc {
                    let v = bm25_term_score(
                        tf as f32,
                        src.effective_doc_len(doc),
                        avgdl,
                        lists[li].idf,
                    );
                    contrib[li] = Some(v);
                    ess_sum += v;
                    *scored += 1;
                    cursors[li] += 1;
                }
            }
        }
        if excluded.contains(&doc) {
            continue;
        }
        let ne_bound = if ne == 0 { 0.0 } else { prefix[ne - 1] };
        if let Some(t) = top.threshold() {
            if ess_sum + ne_bound < t {
                continue;
            }
        }
        for &li in &by_ub[..ne] {
            if let Some(tf) = tf_of(&lists[li].post, doc) {
                contrib[li] = Some(bm25_term_score(
                    tf as f32,
                    src.effective_doc_len(doc),
                    avgdl,
                    lists[li].idf,
                ));
                *scored += 1;
            }
        }
        // Canonical sum, in query order, as the exhaustive scorer adds.
        let mut s = 0.0f32;
        let mut first = true;
        for v in contrib.iter().flatten() {
            if first {
                s = *v;
                first = false;
            } else {
                s += *v;
            }
        }
        top.offer(doc, s);
        ne = essential_start(top.threshold()).max(ne);
    }
    top.into_sorted()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lex_bm25::{Bm25Index, LexBm25Segment, SearchMode, SearchOutput, TopK as Top};

    struct Rng(u64);
    impl Rng {
        fn next(&mut self, m: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % m
        }
    }

    /// A Zipf-skewed corpus: word `w0` is in most documents, `w59` in few. SYNTHETIC.
    fn corpus(seed: u64, docs: u64) -> Vec<(u64, String)> {
        let mut r = Rng(seed);
        (0..docs)
            .map(|id| {
                let len = 5 + r.next(26);
                let words: Vec<String> = (0..len)
                    .map(|_| {
                        // Rank r with probability proportional to 1/(r+1): take the min of two draws, twice.
                        let a = r.next(60).min(r.next(60)).min(r.next(60));
                        format!("w{a:02}")
                    })
                    .collect();
                (id, words.join(" "))
            })
            .collect()
    }

    fn with_searcher<R>(docs: &[(u64, String)], f: impl FnOnce(&Bm25Searcher<'_>) -> R) -> R {
        let bytes = Bm25Index::build(docs.iter().map(|(i, t)| (*i, t.as_str()))).segment_bytes();
        let seg = LexBm25Segment::open(&bytes).expect("segment");
        f(&Bm25Searcher::new(vec![seg]))
    }

    fn exhaustive(
        s: &Bm25Searcher<'_>,
        terms: &[&str],
        mode: SearchMode,
        k: usize,
    ) -> Vec<(u64, f32)> {
        match s.search(terms, mode, Top::Hits(k)).unwrap() {
            SearchOutput::Hits(h) => h,
            SearchOutput::Count(_) => unreachable!(),
        }
    }

    fn pick_terms(r: &mut Rng, n: usize) -> Vec<String> {
        let mut t: Vec<String> = Vec::new();
        while t.len() < n {
            let w = format!("w{:02}", r.next(60).min(r.next(60)));
            if !t.contains(&w) {
                t.push(w);
            }
        }
        t
    }

    fn txt(q: &str) -> Vec<String> {
        q.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn the_parser_reads_operators_phrases_and_words() {
        let p = parse("+rust -java \"memory safety\" async", Occur::Should);
        assert_eq!(p.clauses.len(), 4);
        assert_eq!(
            (
                p.clauses[0].terms.clone(),
                p.clauses[0].occur,
                p.clauses[0].explicit
            ),
            (txt("rust"), Occur::Must, true)
        );
        assert_eq!(
            (p.clauses[1].terms.clone(), p.clauses[1].occur),
            (txt("java"), Occur::MustNot)
        );
        assert!(
            p.clauses[2].phrase
                && p.clauses[2].terms == txt("memory safety")
                && p.clauses[2].occur == Occur::Must
        );
        assert_eq!(
            (
                p.clauses[3].terms.clone(),
                p.clauses[3].occur,
                p.clauses[3].explicit
            ),
            (txt("async"), Occur::Should, false)
        );
        // The default applies to bare words only.
        assert_eq!(
            parse("a1 b2", Occur::Must)
                .clauses
                .iter()
                .filter(|c| c.occur == Occur::Must)
                .count(),
            2
        );
        // A hyphen inside a word is not an operator.
        let h = parse("foo-bar", Occur::Should);
        assert_eq!(
            h.clauses
                .iter()
                .map(|c| c.terms[0].as_str())
                .collect::<Vec<_>>(),
            vec!["foo", "bar"]
        );
        assert!(h.clauses.iter().all(|c| c.occur == Occur::Should));
        // An unclosed quote runs to the end; repeats and noise vanish.
        assert!(parse("\"alpha beta", Occur::Should).clauses[0].phrase);
        assert_eq!(parse("a1 a1 + - ! x", Occur::Should).clauses.len(), 1);
        assert!(parse("", Occur::Should).clauses.is_empty());
    }

    /// The planner and the exhaustive scorer return the same hits, bit for bit, over many
    /// queries, k values and corpora, for any-term and all-terms queries.
    #[test]
    fn pruned_and_planned_results_equal_the_exhaustive_scorer_exactly() {
        let mut checked = 0;
        for seed in [1u64, 7, 99] {
            let docs = corpus(seed, 700);
            with_searcher(&docs, |s| {
                let mut r = Rng(seed * 31 + 5);
                for _ in 0..120 {
                    let n = 2 + r.next(5) as usize;
                    let terms = pick_terms(&mut r, n);
                    let refs: Vec<&str> = terms.iter().map(String::as_str).collect();
                    let q = terms.join(" ");
                    for k in [1usize, 3, 10, 50, 5000] {
                        let opts = PlanOptions {
                            k,
                            ..PlanOptions::default()
                        };
                        let any = search(s, &q, false, &opts);
                        assert_eq!(
                            any.hits,
                            exhaustive(s, &refs, SearchMode::Union, k),
                            "union k={k} q={q}"
                        );
                        let all = search(s, &q, true, &opts);
                        assert_eq!(
                            all.hits,
                            exhaustive(s, &refs, SearchMode::Intersection, k),
                            "intersection k={k} q={q}"
                        );
                        checked += 2;
                    }
                }
            });
        }
        assert!(checked >= 3000, "{checked}");
    }

    #[test]
    fn maxscore_scores_far_fewer_postings_and_the_report_says_so() {
        let docs = corpus(42, 4000);
        with_searcher(&docs, |s| {
            // A very common term with two rarer ones is exactly the case pruning is for.
            let opts = PlanOptions {
                k: 10,
                ..PlanOptions::default()
            };
            let (mut scored, mut total, mut pruned_runs) = (0usize, 0usize, 0usize);
            let mut r = Rng(77);
            for _ in 0..60 {
                let mut terms = vec!["w00".to_string()];
                terms.extend(pick_terms(&mut r, 3).into_iter().filter(|t| t != "w00"));
                let q = terms.join(" ");
                let refs: Vec<&str> = terms.iter().map(String::as_str).collect();
                let p = search(s, &q, false, &opts);
                assert_eq!(p.hits, exhaustive(s, &refs, SearchMode::Union, 10), "{q}");
                if p.report.strategy == Strategy::UnionMaxScore {
                    pruned_runs += 1;
                    scored += p.report.postings_scored;
                    total += p.report.postings_total;
                }
            }
            assert!(pruned_runs >= 50);
            assert!(scored < total, "pruning scored {scored} of {total}");
            println!("MAXSCORE SYNTHETIC zipf corpus, 4000 docs, k=10: scored {scored} of {total} postings ({:.1}%)", 100.0 * scored as f64 / total as f64);
        });
    }

    #[test]
    fn counts_are_exact() {
        let docs = corpus(5, 500);
        with_searcher(&docs, |s| {
            for q in ["w03 w10", "w00 w01 w02", "w30"] {
                let terms: Vec<&str> = q.split(' ').collect();
                let union = match s.search(&terms, SearchMode::Union, Top::Count).unwrap() {
                    SearchOutput::Count(n) => n,
                    _ => unreachable!(),
                };
                let o = PlanOptions {
                    k: 5,
                    result_type: ResultType::Count,
                    relax_if_short: false,
                };
                let c = search(s, q, false, &o);
                assert_eq!((c.count, c.hits.len()), (Some(union), 0), "{q}");
                let tc = search(
                    s,
                    q,
                    false,
                    &PlanOptions {
                        result_type: ResultType::TopkCount,
                        ..o
                    },
                );
                assert_eq!(tc.count, Some(union));
                assert_eq!(tc.hits.len(), 5.min(union));
                let inter = match s
                    .search(&terms, SearchMode::Intersection, Top::Count)
                    .unwrap()
                {
                    SearchOutput::Count(n) => n,
                    _ => unreachable!(),
                };
                assert_eq!(search(s, q, true, &o).count, Some(inter), "{q}");
            }
        });
    }

    #[test]
    fn required_optional_and_excluded_terms_combine_as_a_boolean_query() {
        let docs = corpus(11, 800);
        with_searcher(&docs, |s| {
            let (a, b, c) = ("w02", "w05", "w01");
            let only = |t: &str| exhaustive(s, &[t], SearchMode::Union, usize::MAX);
            let a_hits = only(a);
            let b_map: HashMap<u64, f32> = only(b).into_iter().collect();
            let c_ids: HashSet<u64> = only(c).into_iter().map(|(d, _)| d).collect();
            let mut want: Vec<(u64, f32)> = a_hits
                .into_iter()
                .filter(|(d, _)| !c_ids.contains(d))
                .map(|(d, sa)| (d, b_map.get(&d).map_or(sa, |sb| sa + sb)))
                .collect();
            want.sort_by(|x, y| y.1.partial_cmp(&x.1).unwrap().then(x.0.cmp(&y.0)));
            let got = search(
                s,
                &format!("+{a} {b} -{c}"),
                false,
                &PlanOptions {
                    k: 20,
                    ..PlanOptions::default()
                },
            );
            assert_eq!(got.report.strategy, Strategy::Boolean);
            assert_eq!(got.hits, want.iter().copied().take(20).collect::<Vec<_>>());
            assert!(
                got.hits.iter().all(|(d, _)| !c_ids.contains(d)),
                "excluded documents never appear"
            );
        });
    }

    #[test]
    fn a_short_all_terms_query_relaxes_but_an_explicit_plus_does_not() {
        let docs = vec![
            (1u64, "alpha beta gamma".to_string()),
            (2, "alpha beta".to_string()),
            (3, "alpha delta".to_string()),
            (4, "beta delta".to_string()),
        ];
        with_searcher(&docs, |s| {
            let o = PlanOptions {
                k: 10,
                relax_if_short: true,
                ..PlanOptions::default()
            };
            let strict = search(
                s,
                "alpha beta gamma",
                true,
                &PlanOptions {
                    relax_if_short: false,
                    ..o
                },
            );
            assert_eq!(strict.hits.iter().map(|h| h.0).collect::<Vec<_>>(), vec![1]);
            let relaxed = search(s, "alpha beta gamma", true, &o);
            assert!(relaxed.report.relaxed, "{:?}", relaxed.report);
            let ids: HashSet<u64> = relaxed.hits.iter().map(|h| h.0).collect();
            assert_eq!(ids, HashSet::from([1, 2, 3, 4]), "any-term union");
            assert_eq!(relaxed.hits[0].0, 1, "the full match still ranks first");
            // The user said +: no relaxing.
            let explicit = search(s, "+alpha +beta +gamma", false, &o);
            assert!(!explicit.report.relaxed);
            assert_eq!(
                explicit.hits.iter().map(|h| h.0).collect::<Vec<_>>(),
                vec![1]
            );
            // Not short: not relaxed.
            let enough = search(s, "alpha beta", true, &PlanOptions { k: 2, ..o });
            assert!(!enough.report.relaxed);
        });
    }

    #[test]
    fn degenerate_queries_are_empty_and_phrases_are_flagged_unverified() {
        let docs = vec![
            (1u64, "red apple pie".to_string()),
            (2, "apple red tart".to_string()),
        ];
        with_searcher(&docs, |s| {
            let o = PlanOptions::default();
            assert_eq!(
                search(s, "-red", false, &o).report.strategy,
                Strategy::Empty,
                "NOT alone matches nothing"
            );
            assert!(search(s, "", false, &o).hits.is_empty());
            assert!(
                search(s, "+zzzz red", false, &o).hits.is_empty(),
                "a required term nobody has"
            );
            assert!(
                search(s, "red -red", false, &o).hits.is_empty(),
                "required and excluded excludes"
            );
            // A phrase answers as all its terms: both documents have both words, in either order.
            let p = search(s, "\"red apple\"", false, &o);
            assert!(p.report.phrase_unverified);
            assert_eq!(
                p.hits.len(),
                2,
                "word order is not checked, and the report says so"
            );
            assert!(p.report.notes.iter().any(|n| n.contains("word order")));
            assert!(!search(s, "red apple", false, &o).report.phrase_unverified);
        });
    }

    #[test]
    fn k_zero_and_an_empty_index_do_not_panic() {
        with_searcher(&[], |s| {
            assert!(search(s, "anything here", false, &PlanOptions::default())
                .hits
                .is_empty());
        });
        let docs = corpus(3, 50);
        with_searcher(&docs, |s| {
            let p = search(
                s,
                "w00 w01",
                false,
                &PlanOptions {
                    k: 0,
                    result_type: ResultType::TopkCount,
                    relax_if_short: false,
                },
            );
            assert!(p.hits.is_empty() && p.count.is_some());
        });
    }
}

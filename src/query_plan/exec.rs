//! Plan and execute: the dispatch SeekStorm does inside `search_lexical_shard`, over cells.
//!
//! # Shards
//!
//! A shard is a [`PostingSource`] over a disjoint set of documents. A search takes any number of
//! them and runs one plan.
//!
//! 1. **Statistics merge by sum.** BM25 needs the corpus-wide `N`, `avgdl` and a term's `df`. Each
//!    is a sum over shards (`n_docs`, `total_tokens`, postings count), so they merge exactly and
//!    every shard scores with the same idf. (A per-shard idf, which is what a sharded engine gets
//!    when each shard scores alone, ranks the same document differently depending on which shard
//!    holds it.)
//! 2. **Each shard scores into cells** ([`super::score`]) and keeps its own top-k.
//! 3. **Top-ks merge.** Scores are fixed-point integers, so the order is total and the merge of
//!    per-shard top-ks is exactly the top-k of the whole.
//!
//! Which documents a shard holds does not change the answer. The tests split a corpus at random,
//! into 1 to 7 shards, and require the same result every time.
//!
//! # Pruning
//!
//! A candidate's cell has two channels: the exact score so far (lower) and that plus a bound on
//! every term not yet scored (upper). When the upper channel is below the k-th score the candidate
//! is **discarded**, the hyperbolic face's one lossy operation, and nothing about it is computed.

use apeiron::Cell;

use super::list::{tf_of, DocSet, List, PostingSource};
use super::parse::{parse, Occur, ParsedQuery};
use super::score::{exact, lower, pending, quantize, upper};
use super::topk::{Ranked, TopK};
use super::{PlanOptions, Planned, Report, ResultType, Strategy};
use crate::lex_bm25::bm25_term_score;

/// Parses `q` and runs it over one source. `default_all` makes bare terms required.
pub fn search<P: PostingSource>(
    src: &P,
    q: &str,
    default_all: bool,
    opts: &PlanOptions,
) -> Planned {
    search_sharded(&[src], q, default_all, opts)
}

/// Parses `q` and runs it over the shards.
pub fn search_sharded<P: PostingSource>(
    shards: &[&P],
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
    execute_sharded(shards, &parsed, opts)
}

/// Plans and runs a parsed query over one source.
pub fn execute<P: PostingSource>(src: &P, q: &ParsedQuery, opts: &PlanOptions) -> Planned {
    execute_sharded(&[src], q, opts)
}

/// Plans and runs a parsed query over the shards, relaxing a short implicit all-terms query.
pub fn execute_sharded<P: PostingSource>(
    shards: &[&P],
    q: &ParsedQuery,
    opts: &PlanOptions,
) -> Planned {
    let first = run(shards, q, opts, false);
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
        let mut second = run(shards, q, opts, true);
        second.report.relaxed = true;
        second
            .report
            .notes
            .push("all-terms query returned fewer than k; reran as any-term".into());
        return second;
    }
    first
}

/// One shard's answer.
struct ShardOut {
    hits: Vec<(u64, i64)>,
    count: Option<usize>,
    scored: usize,
}

fn run<P: PostingSource>(
    shards: &[&P],
    q: &ParsedQuery,
    opts: &PlanOptions,
    relax: bool,
) -> Planned {
    let mut notes: Vec<String> = Vec::new();
    let mut phrase_unconfirmed = false;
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
            phrase_unconfirmed = true;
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
    if phrase_unconfirmed {
        notes.push(
            "phrase terms are all required; word order is not checked (no positions stored)".into(),
        );
    }

    let ty = opts.result_type;
    let mut report = Report {
        strategy: Strategy::Empty,
        relaxed: false,
        phrase_unconfirmed,
        terms: Vec::new(),
        postings_scored: 0,
        postings_total: 0,
        notes,
    };
    let empty = |mut report: Report, why: &str| {
        report.notes.push(why.into());
        Planned {
            hits: Vec::new(),
            count: (ty != ResultType::Topk).then_some(0),
            report,
        }
    };
    if must.is_empty() && should.is_empty() {
        return empty(report, "no positive term to match");
    }

    // 1. Statistics merge by sum: N, total tokens, and each term's document frequency.
    let n_docs: usize = shards.iter().map(|s| s.n_docs()).sum();
    let tokens: u64 = shards.iter().map(|s| s.total_tokens()).sum();
    let avgdl = if n_docs == 0 {
        1.0
    } else {
        tokens as f32 / n_docs as f32
    };
    let n = n_docs.max(1) as f32;
    let positive: Vec<&String> = must.iter().chain(&should).collect();
    // postings[shard][term]
    let postings: Vec<Vec<Vec<(u64, u32)>>> = shards
        .iter()
        .map(|s| positive.iter().map(|t| s.postings(t)).collect())
        .collect();
    let df: Vec<usize> = (0..positive.len())
        .map(|t| postings.iter().map(|p| p[t].len()).sum())
        .collect();
    let idf: Vec<f32> = df
        .iter()
        .map(|d| bm25::idf(*d as f32, n).max(0.0))
        .collect();
    report.terms = positive
        .iter()
        .zip(&df)
        .map(|(t, d)| ((*t).clone(), *d))
        .collect();
    report.postings_total = df.iter().sum();

    // A required term nobody has: nothing can match.
    if (0..must.len()).any(|i| df[i] == 0) {
        return empty(report, "a required term has no postings");
    }

    let k = opts.k;
    report.strategy = if !must.is_empty() {
        if should.is_empty() && must.len() == 1 {
            Strategy::SingleTerm
        } else if should.is_empty() {
            Strategy::Intersection
        } else {
            Strategy::Boolean
        }
    } else if should.len() == 1 {
        Strategy::SingleTerm
    } else if ty != ResultType::Count && k > 0 {
        Strategy::UnionMaxScore
    } else {
        Strategy::UnionExhaustive
    };

    // 2. Each shard scores into cells and keeps its own top-k.
    let mut outs: Vec<ShardOut> = Vec::with_capacity(shards.len());
    for (si, src) in shards.iter().enumerate() {
        let lists: Vec<List> = positive
            .iter()
            .enumerate()
            .map(|(t, _)| List::new(postings[si][t].clone(), idf[t], avgdl))
            .collect();
        let (must_lists, should_lists) = lists.split_at(must.len());
        let excluded: DocSet = must_not
            .iter()
            .flat_map(|t| src.postings(t).into_iter().map(|(d, _)| d))
            .collect();
        outs.push(run_shard(
            *src,
            must_lists,
            should_lists,
            &excluded,
            opts,
            avgdl,
            report.strategy,
        ));
    }

    // 3. Top-ks merge: integer scores make the order total, so this is the top-k of the whole.
    report.postings_scored = outs.iter().map(|o| o.scored).sum();
    let mut all: Vec<Ranked> = outs
        .iter()
        .flat_map(|o| o.hits.iter().map(|&(doc, score)| Ranked { score, doc }))
        .collect();
    all.sort_by(|a, b| b.cmp(a));
    all.truncate(if ty == ResultType::Count { 0 } else { k });
    let count = match ty {
        ResultType::Topk => None,
        _ => Some(outs.iter().filter_map(|o| o.count).sum()),
    };
    Planned {
        hits: all.into_iter().map(|r| (r.doc, r.score)).collect(),
        count,
        report,
    }
}

/// A posting's fixed-point score under the corpus-wide statistics.
fn contribution<P: PostingSource>(src: &P, l: &List, doc: u64, tf: u32, avgdl: f32) -> i64 {
    quantize(bm25_term_score(
        tf as f32,
        src.effective_doc_len(doc),
        avgdl,
        l.idf,
    ))
}

fn run_shard<P: PostingSource>(
    src: &P,
    must: &[List],
    should: &[List],
    excluded: &DocSet,
    opts: &PlanOptions,
    avgdl: f32,
    strategy: Strategy,
) -> ShardOut {
    let ty = opts.result_type;
    let want_hits = ty != ResultType::Count;
    let mut scored = 0usize;

    if !must.is_empty() {
        // A required term this shard has no postings for: none of its documents match.
        if must.iter().any(|l| l.post.is_empty()) {
            return ShardOut {
                hits: Vec::new(),
                count: (ty != ResultType::Topk).then_some(0),
                scored,
            };
        }
        // Required terms drive: rarest first, the rest probed.
        let mut order: Vec<usize> = (0..must.len()).collect();
        order.sort_by_key(|&i| must[i].post.len());
        let driver = &must[order[0]];
        let mut top = TopK::new(if want_hits { opts.k } else { 0 });
        let mut matched = 0usize;
        'docs: for &(doc, _) in &driver.post {
            if excluded.has(doc) {
                continue;
            }
            for &i in order.iter().skip(1) {
                if tf_of(&must[i].post, doc).is_none() {
                    continue 'docs;
                }
            }
            matched += 1;
            if !want_hits {
                continue;
            }
            let mut cell = Cell::<i64>::zero();
            for l in must.iter().chain(should) {
                if let Some(tf) = tf_of(&l.post, doc) {
                    cell = cell.add(exact(contribution(src, l, doc, tf, avgdl)));
                    scored += 1;
                }
            }
            top.offer(doc, lower(cell));
        }
        return ShardOut {
            hits: if want_hits {
                top.into_sorted()
            } else {
                Vec::new()
            },
            count: (ty != ResultType::Topk).then_some(matched),
            scored,
        };
    }

    // Optional terms only: a union.
    let union_count = || -> usize {
        let mut ids: Vec<u64> = should
            .iter()
            .flat_map(|l| l.post.iter().map(|(d, _)| *d))
            .filter(|d| !excluded.has(*d))
            .collect();
        ids.sort_unstable();
        ids.dedup();
        ids.len()
    };
    if ty == ResultType::Count {
        return ShardOut {
            hits: Vec::new(),
            count: Some(union_count()),
            scored,
        };
    }
    let hits = if strategy == Strategy::UnionMaxScore {
        max_score(src, should, excluded, opts.k, avgdl, &mut scored)
    } else {
        let mut top = TopK::new(opts.k);
        for l in should {
            // One list (SingleTerm), or k == 0.
            for &(doc, tf) in &l.post {
                if !excluded.has(doc) {
                    top.offer(doc, contribution(src, l, doc, tf, avgdl));
                    scored += 1;
                }
            }
        }
        top.into_sorted()
    };
    ShardOut {
        hits,
        count: (ty == ResultType::TopkCount).then(union_count),
        scored,
    }
}

/// MaxScore top-k over a union of lists, with the candidate as a hyperbolic cell. Exact.
///
/// Lists are ordered by bound. The weakest prefix whose summed bound is below the current k-th
/// score is *non-essential*: a document found only there cannot reach the top-k. Candidates come
/// from the essential lists. A candidate's cell is the exact contributions found so far plus the
/// non-essential bound as a pending cell; if its **upper** channel is below the k-th score the
/// candidate is discarded unscored, otherwise the non-essential lists are probed and the cell's two
/// channels meet.
fn max_score<P: PostingSource>(
    src: &P,
    lists: &[List],
    excluded: &DocSet,
    k: usize,
    avgdl: f32,
    scored: &mut usize,
) -> Vec<(u64, i64)> {
    let mut by_ub: Vec<usize> = (0..lists.len()).collect();
    by_ub.sort_by_key(|&i| lists[i].ub);
    // Prefix sums of the (even) bounds, capped so a pile of unbounded terms cannot overflow.
    let cap = 1i64 << 60;
    let mut prefix: Vec<i64> = Vec::with_capacity(lists.len());
    let mut acc = 0i64;
    for &i in &by_ub {
        acc = (acc + lists[i].ub).min(cap);
        prefix.push(acc);
    }
    let mut cursors = vec![0usize; lists.len()];
    let mut top = TopK::new(k);
    let essential_start = |theta: Option<i64>| -> usize {
        match theta {
            None => 0,
            Some(t) => prefix.iter().take_while(|&&p| p < t).count(),
        }
    };
    // `ne` lists are non-essential: the first `ne` of `by_ub`.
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
        let mut cell = Cell::<i64>::zero();
        for &li in &by_ub[ne..] {
            if let Some(&(d, tf)) = lists[li].post.get(cursors[li]) {
                if d == doc {
                    cell = cell.add(exact(contribution(src, &lists[li], doc, tf, avgdl)));
                    *scored += 1;
                    cursors[li] += 1;
                }
            }
        }
        if excluded.has(doc) {
            continue;
        }
        // The discard: what this cell could still become, given the lists not yet probed.
        let ne_bound = if ne == 0 { 0 } else { prefix[ne - 1] };
        if let Some(t) = top.threshold() {
            if upper(cell.add(pending(ne_bound))) < t {
                continue;
            }
        }
        for &li in &by_ub[..ne] {
            if let Some(tf) = tf_of(&lists[li].post, doc) {
                cell = cell.add(exact(contribution(src, &lists[li], doc, tf, avgdl)));
                *scored += 1;
            }
        }
        top.offer(doc, lower(cell));
        ne = essential_start(top.threshold()).max(ne);
    }
    top.into_sorted()
}

//! Plan and execute: the dispatch SeekStorm does inside `search_lexical_shard`.

use super::list::{tf_of, DocSet, List, PostingSource};
use super::parse::{parse, Occur, ParsedQuery};
use super::topk::TopK;
use super::{PlanOptions, Planned, Report, ResultType, Strategy};
use crate::lex_bm25::bm25_term_score;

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
    let load = |term: &String| -> List { List::new(term.clone(), src.postings(term), n, avgdl) };
    let must_lists: Vec<List> = must.iter().map(load).collect();
    let should_lists: Vec<List> = should.iter().map(load).collect();
    let excluded: DocSet = must_not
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
            if excluded.has(doc) {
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
                .filter(|d| !excluded.has(*d))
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
                            if !excluded.has(doc) {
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
    excluded: &DocSet,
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
        // Block-max: every list has a bound for this doc, from the block it falls in. If those cannot
        // reach the k-th score, no doc up to the first block edge can either, so the essential cursors
        // jump past it without scoring anything.
        if let Some(t) = top.threshold() {
            let mut sum = 0.0f32;
            let mut limit = u64::MAX;
            for l in lists {
                let (b, upto) = l.cover(doc);
                sum += b;
                limit = limit.min(upto);
            }
            if sum < t {
                for &li in &by_ub[ne..] {
                    let c = lists[li].post.partition_point(|p| p.0 <= limit);
                    cursors[li] = cursors[li].max(c);
                }
                continue;
            }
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
        if excluded.has(doc) {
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

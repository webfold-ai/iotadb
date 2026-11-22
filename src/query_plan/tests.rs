#![cfg(test)]

use std::collections::{HashMap, HashSet};

use super::*;
use crate::lex_bm25::Bm25Searcher;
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

fn exhaustive(s: &Bm25Searcher<'_>, terms: &[&str], mode: SearchMode, k: usize) -> Vec<(u64, f32)> {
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

#![cfg(test)]

use std::collections::{HashMap, HashSet};

use super::score::{quantize, to_f64};
use super::*;
use crate::lex_bm25::{
    bm25_term_score, Bm25Index, Bm25Searcher, LexBm25Segment, SearchMode, SearchOutput, TopK as Top,
};

struct Rng(u64);
impl Rng {
    fn next(&mut self, m: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % m
    }
}

/// A Zipf-skewed corpus: word `w00` is in most documents, `w59` in few. SYNTHETIC.
fn corpus(seed: u64, docs: u64) -> Vec<(u64, String)> {
    let mut r = Rng(seed);
    (0..docs)
        .map(|id| {
            let len = 5 + r.next(26);
            let words: Vec<String> = (0..len)
                .map(|_| {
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

/// The corpus split into `n` shards by `assign`, each shard its own searcher over its own documents.
fn with_shards<R>(
    docs: &[(u64, String)],
    n: usize,
    assign: &dyn Fn(u64) -> usize,
    f: impl FnOnce(&[&Bm25Searcher<'_>]) -> R,
) -> R {
    let mut parts: Vec<Vec<(u64, &str)>> = vec![Vec::new(); n];
    for (id, t) in docs {
        parts[assign(*id) % n].push((*id, t.as_str()));
    }
    let bytes: Vec<Vec<u8>> = parts
        .iter()
        .map(|p| Bm25Index::build(p.iter().copied()).segment_bytes())
        .collect();
    let searchers: Vec<Bm25Searcher<'_>> = bytes
        .iter()
        .map(|b| Bm25Searcher::new(vec![LexBm25Segment::open(b).expect("segment")]))
        .collect();
    let refs: Vec<&Bm25Searcher<'_>> = searchers.iter().collect();
    f(&refs)
}

/// The oracle: every posting's fixed-point score summed, with no pruning, no planner and no cells.
/// Independent of the code under test; it shares only the per-posting `bm25_term_score` and `quantize`.
fn oracle(
    s: &Bm25Searcher<'_>,
    must: &[&str],
    should: &[&str],
    not: &[&str],
    k: usize,
) -> (Vec<(u64, i64)>, usize) {
    let n = s.n_docs().max(1) as f32;
    let avgdl = s.total_tokens() as f32 / s.n_docs().max(1) as f32;
    let terms: Vec<&str> = must.iter().chain(should).copied().collect();
    let posts: Vec<Vec<(u64, u32)>> = terms.iter().map(|t| s.merged_postings(t)).collect();
    let excluded: HashSet<u64> = not
        .iter()
        .flat_map(|t| s.merged_postings(t).into_iter().map(|(d, _)| d))
        .collect();
    let mut cand: HashSet<u64> = HashSet::new();
    if must.is_empty() {
        for p in &posts {
            cand.extend(p.iter().map(|(d, _)| *d));
        }
    } else {
        cand.extend(posts[0].iter().map(|(d, _)| *d));
        for p in &posts[1..must.len()] {
            let ids: HashSet<u64> = p.iter().map(|(d, _)| *d).collect();
            cand.retain(|d| ids.contains(d));
        }
    }
    cand.retain(|d| !excluded.contains(d));
    let mut scored: Vec<(u64, i64)> = cand
        .iter()
        .map(|&doc| {
            let mut sum = 0i64;
            for (t, p) in terms.iter().zip(&posts) {
                if let Ok(i) = p.binary_search_by_key(&doc, |(d, _)| *d) {
                    let idf = bm25::idf(p.len() as f32, n).max(0.0);
                    sum += quantize(bm25_term_score(
                        p[i].1 as f32,
                        s.effective_doc_len(doc),
                        avgdl,
                        idf,
                    ));
                    let _ = t;
                }
            }
            (doc, sum)
        })
        .collect();
    let count = scored.len();
    scored.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.truncate(k);
    (scored, count)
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

fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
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
    assert_eq!(
        parse("a1 b2", Occur::Must)
            .clauses
            .iter()
            .filter(|c| c.occur == Occur::Must)
            .count(),
        2
    );
    let h = parse("foo-bar", Occur::Should);
    assert_eq!(
        h.clauses
            .iter()
            .map(|c| c.terms[0].as_str())
            .collect::<Vec<_>>(),
        vec!["foo", "bar"]
    );
    assert!(parse("\"alpha beta", Occur::Should).clauses[0].phrase);
    assert_eq!(parse("a1 a1 + - ! x", Occur::Should).clauses.len(), 1);
    assert!(parse("", Occur::Should).clauses.is_empty());
}

/// The planner equals the integer oracle, hit for hit and score for score, for any-term and all-terms
/// queries over several corpora and k values.
#[test]
fn planned_results_equal_the_integer_oracle_exactly() {
    let mut checked = 0;
    for seed in [1u64, 7, 99] {
        let docs = corpus(seed, 700);
        with_searcher(&docs, |s| {
            let mut r = Rng(seed * 31 + 5);
            for _ in 0..120 {
                let terms = {
                    let n = 2 + r.next(5) as usize;
                    pick_terms(&mut r, n)
                };
                let q = terms.join(" ");
                let t = refs(&terms);
                for k in [1usize, 3, 10, 50, 5000] {
                    let opts = PlanOptions {
                        k,
                        ..PlanOptions::default()
                    };
                    let any = search(s, &q, false, &opts);
                    assert_eq!(any.hits, oracle(s, &[], &t, &[], k).0, "union k={k} q={q}");
                    let all = search(s, &q, true, &opts);
                    assert_eq!(all.hits, oracle(s, &t, &[], &[], k).0, "all k={k} q={q}");
                    checked += 2;
                }
            }
        });
    }
    assert!(checked >= 3000, "{checked}");
}

/// Accumulation is order-free, so the order the terms are written in cannot change the answer.
/// (With an `f32` sum it can, at the last bit, and that is how a top-k reorders.)
#[test]
fn the_order_of_the_query_terms_does_not_change_the_result() {
    let docs = corpus(21, 900);
    with_searcher(&docs, |s| {
        let mut r = Rng(5);
        for _ in 0..80 {
            let mut terms = {
                let n = 3 + r.next(4) as usize;
                pick_terms(&mut r, n)
            };
            let opts = PlanOptions {
                k: 20,
                ..PlanOptions::default()
            };
            let want = search(s, &terms.join(" "), false, &opts).hits;
            for _ in 0..6 {
                // A random permutation.
                for i in (1..terms.len()).rev() {
                    terms.swap(i, r.next(i as u64 + 1) as usize);
                }
                assert_eq!(
                    search(s, &terms.join(" "), false, &opts).hits,
                    want,
                    "{terms:?}"
                );
            }
        }
    });
}

/// However the corpus is split into shards, and in whatever order they are listed, the answer is
/// the unsharded answer: statistics merge by sum, top-ks merge exactly.
#[test]
fn any_split_into_shards_gives_the_unsharded_answer() {
    let docs = corpus(33, 1200);
    let mut checked = 0;
    with_searcher(&docs, |whole| {
        for n in [1usize, 2, 3, 5, 7] {
            for salt in [1u64, 2] {
                let assign = move |id: u64| {
                    (id.wrapping_add(salt).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 33) as usize
                };
                with_shards(&docs, n, &assign, |shards| {
                    let mut r = Rng(n as u64 * 13 + salt);
                    for _ in 0..40 {
                        let terms = {
                            let n = 2 + r.next(4) as usize;
                            pick_terms(&mut r, n)
                        };
                        let q = format!("+{} {} -{}", terms[0], terms[1], pick_terms(&mut r, 1)[0]);
                        for (query, all) in [
                            (terms.join(" "), false),
                            (terms.join(" "), true),
                            (q, false),
                        ] {
                            for ty in [ResultType::Topk, ResultType::TopkCount, ResultType::Count] {
                                let opts = PlanOptions {
                                    k: 15,
                                    result_type: ty,
                                    relax_if_short: false,
                                };
                                let want = search(whole, &query, all, &opts);
                                let got = search_sharded(shards, &query, all, &opts);
                                assert_eq!(got.hits, want.hits, "n={n} {query:?} {ty:?}");
                                assert_eq!(got.count, want.count, "n={n} {query:?} {ty:?} count");
                                // Reversed shard order: the merge is order-free.
                                let rev: Vec<&Bm25Searcher<'_>> =
                                    shards.iter().rev().copied().collect();
                                assert_eq!(
                                    search_sharded(&rev, &query, all, &opts).hits,
                                    want.hits
                                );
                                checked += 1;
                            }
                        }
                    }
                });
            }
        }
    });
    assert!(checked >= 1000, "{checked}");
}

#[test]
fn maxscore_discards_most_candidates_and_the_report_says_so() {
    let docs = corpus(42, 4000);
    with_searcher(&docs, |s| {
        let opts = PlanOptions {
            k: 10,
            ..PlanOptions::default()
        };
        let (mut scored, mut total, mut runs) = (0usize, 0usize, 0usize);
        let mut r = Rng(77);
        for _ in 0..60 {
            let mut terms = vec!["w00".to_string()];
            terms.extend(pick_terms(&mut r, 3).into_iter().filter(|t| t != "w00"));
            let q = terms.join(" ");
            let p = search(s, &q, false, &opts);
            assert_eq!(p.hits, oracle(s, &[], &refs(&terms), &[], 10).0, "{q}");
            if p.report.strategy == Strategy::UnionMaxScore {
                runs += 1;
                scored += p.report.postings_scored;
                total += p.report.postings_total;
            }
        }
        assert!(runs >= 50);
        assert!(scored < total, "pruning scored {scored} of {total}");
        println!(
            "MAXSCORE SYNTHETIC zipf corpus, 4000 docs, k=10: scored {scored} of {total} postings ({:.1}%)",
            100.0 * scored as f64 / total as f64
        );
    });
}

#[test]
fn counts_are_exact() {
    let docs = corpus(5, 500);
    with_searcher(&docs, |s| {
        for q in ["w03 w10", "w00 w01 w02", "w30"] {
            let t: Vec<&str> = q.split(' ').collect();
            let o = PlanOptions {
                k: 5,
                result_type: ResultType::Count,
                relax_if_short: false,
            };
            let c = search(s, q, false, &o);
            assert_eq!(
                (c.count, c.hits.len()),
                (Some(oracle(s, &[], &t, &[], 5).1), 0),
                "{q}"
            );
            let tc = search(
                s,
                q,
                false,
                &PlanOptions {
                    result_type: ResultType::TopkCount,
                    ..o
                },
            );
            assert_eq!(tc.count, Some(oracle(s, &[], &t, &[], 5).1));
            assert_eq!(tc.hits.len(), 5.min(oracle(s, &[], &t, &[], 5).1));
            assert_eq!(
                search(s, q, true, &o).count,
                Some(oracle(s, &t, &[], &[], 5).1),
                "{q}"
            );
        }
    });
}

#[test]
fn required_optional_and_excluded_terms_combine_as_a_boolean_query() {
    let docs = corpus(11, 800);
    with_searcher(&docs, |s| {
        let (a, b, c) = ("w02", "w05", "w01");
        let want = oracle(s, &[a], &[b], &[c], 20).0;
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
        assert_eq!(got.hits, want);
        let excl: HashSet<u64> = s.merged_postings(c).into_iter().map(|(d, _)| d).collect();
        assert!(got.hits.iter().all(|(d, _)| !excl.contains(d)));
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
        assert_eq!(ids, HashSet::from([1, 2, 3, 4]));
        assert_eq!(relaxed.hits[0].0, 1, "the full match still ranks first");
        let explicit = search(s, "+alpha +beta +gamma", false, &o);
        assert!(!explicit.report.relaxed);
        assert_eq!(
            explicit.hits.iter().map(|h| h.0).collect::<Vec<_>>(),
            vec![1]
        );
        let enough = search(s, "alpha beta", true, &PlanOptions { k: 2, ..o });
        assert!(!enough.report.relaxed);
    });
}

#[test]
fn degenerate_queries_are_empty_and_phrases_are_flagged_unconfirmed() {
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
        assert!(search(s, "+zzzz red", false, &o).hits.is_empty());
        assert!(search(s, "red -red", false, &o).hits.is_empty());
        let p = search(s, "\"red apple\"", false, &o);
        assert!(p.report.phrase_unconfirmed);
        assert_eq!(
            p.hits.len(),
            2,
            "word order is not checked, and the report says so"
        );
        assert!(p.report.notes.iter().any(|n| n.contains("word order")));
        assert!(!search(s, "red apple", false, &o).report.phrase_unconfirmed);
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

/// How far the fixed-point ranking is from the f32 scorer in `lex_bm25`. A measurement, not a claim
/// of equality: rounding each posting before the sum can reorder a near-tie.
#[test]
fn fixed_point_ranking_against_the_f32_scorer() {
    let docs = corpus(8, 3000);
    with_searcher(&docs, |s| {
        let mut r = Rng(3);
        let (mut queries, mut same_set, mut same_order, mut score_err) =
            (0usize, 0usize, 0usize, 0.0f64);
        for _ in 0..300 {
            let terms = {
                let n = 2 + r.next(4) as usize;
                pick_terms(&mut r, n)
            };
            let t = refs(&terms);
            let SearchOutput::Hits(f32_hits) =
                s.search(&t, SearchMode::Union, Top::Hits(10)).unwrap()
            else {
                unreachable!()
            };
            let ours = search(s, &terms.join(" "), false, &PlanOptions::default()).hits;
            let a: Vec<u64> = f32_hits.iter().map(|h| h.0).collect();
            let b: Vec<u64> = ours.iter().map(|h| h.0).collect();
            queries += 1;
            if a.iter().collect::<HashSet<_>>() == b.iter().collect::<HashSet<_>>() {
                same_set += 1;
            }
            if a == b {
                same_order += 1;
            }
            let fm: HashMap<u64, f32> = f32_hits.into_iter().collect();
            for (d, q) in &ours {
                if let Some(f) = fm.get(d) {
                    score_err = score_err.max((to_f64(*q) - f64::from(*f)).abs());
                }
            }
        }
        println!(
            "FIXED-POINT vs F32 SYNTHETIC: {queries} queries, top-10 same set {same_set}, same order {same_order}, max |score difference| {score_err:.2e}"
        );
        assert!(score_err < 1e-3, "{score_err}");
        assert!(same_set * 100 >= queries * 90, "{same_set}/{queries}");
    });
}

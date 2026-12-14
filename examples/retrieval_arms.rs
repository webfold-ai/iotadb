//! `retrieval_arms` — every retrieval face the engine has, on ONE real corpus, with fusion.
//!
//! The faces are not alternatives; they answer different questions and the engine holds all of
//! them. This measures each arm and their RRF fusion on the same 40-line chunks of a real tree:
//!
//! | arm | primitive | answers |
//! |---|---|---|
//! | lexical | `lex_bm25` (LXS3, BM25 over tokens) | "these words" |
//! | keyword | `LexBm25Segment::prefix_ids` (posting face, prefix membership) | "starts with" |
//! | vector  | `mrl::MrlIndex` over the sigma-cell lift | "looks like this" |
//! | fused   | `vector::rrf` over the three ranked lists | all of the above |
//!
//! Ground truth is exact and checkable: a query is an identifier that occurs in the corpus, and a
//! chunk is correct iff it contains that identifier. So the number is recall@10 of *finding the
//! places the symbol is*, which is what a code search is for.
//!
//! Usage: cargo run --release --example retrieval_arms -- <dir> [--queries 80] [--prefix 64]

use std::path::{Path, PathBuf};

use apeiron::cell::{Cell, Sigma};
use iotadb::lex_bm25::{Bm25Index, Bm25Searcher, LexBm25Segment, SearchMode, SearchOutput, TopK};
use iotadb::mrl::{MrlIndex, MrlProfile};
use iotadb::vector::{rrf, rrf_weighted, Metric};
use iotadb::Store;

const LINES_PER_CHUNK: usize = 40;
const K: usize = 10;

fn files(root: &Path) -> Vec<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    let mut out = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                let name = e.file_name();
                if !matches!(
                    name.to_string_lossy().as_ref(),
                    "target" | ".git" | "node_modules"
                ) {
                    stack.push(p);
                }
            } else if ft.is_file() && p.extension().is_some_and(|x| x == "rs" || x == "md") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn chunks(root: &Path) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for path in files(root) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let end = (i + LINES_PER_CHUNK).min(lines.len());
            let body = lines[i..end].join("\n");
            if body.trim().len() > 32 {
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                out.push((format!("{rel}:{}", i + 1), body));
            }
            i += LINES_PER_CHUNK;
        }
    }
    out
}

/// The sigma-cell lift: char-4grams into `Cell<i64>` of `R[x]/(x^2-sigma)`, read through the
/// hyperbolic channel `upper = a + b`; null cells (zero norm) are the sanctioned discard.
fn embed(text: &str, dim: usize) -> Vec<f32> {
    const SIGMA: Sigma = Sigma::Hyperbolic;
    let bytes = text.as_bytes();
    let mut slots: Store<u32, Cell<i64>> = Store::new();
    if bytes.len() >= 4 {
        for w in bytes.windows(4) {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in w {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            let slot = (h % dim as u64) as u32;
            let sign: i64 = if h >> 63 == 0 { 1 } else { -1 };
            let cur = slots.get(&slot).copied().unwrap_or(Cell::of(0, 0));
            slots.put(slot, Cell::of(cur.a + 1, cur.b + sign));
        }
    }
    let mut v = vec![0.0f32; dim];
    for (slot, cell) in slots.iter() {
        if cell.norm_form(SIGMA) == 0 {
            continue;
        }
        if let Some(up) = cell.upper(SIGMA) {
            v[*slot as usize] = up as f32;
        }
    }
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        for x in &mut v {
            *x /= n;
        }
    }
    v
}

fn recall(ranked: &[u64], truth: &[u64]) -> f64 {
    if truth.is_empty() {
        return 0.0;
    }
    let found = truth.iter().filter(|t| ranked.contains(t)).count();
    found as f64 / truth.len() as f64
}

/// Does the top-k contain ANY correct chunk? The comparable number when `truth` is large: a
/// recall@10 against 30 correct chunks is capped at 0.33 before the arm does anything.
fn hit(ranked: &[u64], truth: &[u64]) -> f64 {
    if truth.is_empty() {
        0.0
    } else if ranked.iter().any(|r| truth.contains(r)) {
        1.0
    } else {
        0.0
    }
}

fn mrr(ranked: &[u64], truth: &[u64]) -> f64 {
    for (i, id) in ranked.iter().enumerate() {
        if truth.contains(id) {
            return 1.0 / (i + 1) as f64;
        }
    }
    0.0
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = PathBuf::from(args.first().expect("usage: retrieval_arms <dir>"));
    let flag = |name: &str, default: usize| -> usize {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let n_queries = flag("--queries", 80);
    let prefix = flag("--prefix", 64);
    let dim = 256usize;

    let corpus = chunks(&root);
    // Real queries: identifiers that occur, spread across the corpus.
    let mut queries: Vec<String> = Vec::new();
    let step = (corpus.len() / n_queries).max(1);
    for (_, body) in corpus.iter().step_by(step) {
        if let Some(q) = body
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .find(|t| t.len() > 6 && t.chars().any(|c| c.is_alphabetic()))
        {
            queries.push(q.to_string());
        }
        if queries.len() >= n_queries {
            break;
        }
    }

    // ── arm 1: lexical, LXS3 ────────────────────────────────────────────────────────────────────
    let lex_index = Bm25Index::build(
        corpus
            .iter()
            .enumerate()
            .map(|(i, (_, t))| (i as u64, t.as_str())),
    );
    let lex_seg = lex_index.segment_bytes();
    let lexical = Bm25Searcher::new(vec![LexBm25Segment::open(&lex_seg).expect("own segment")]);

    // ── arm 2: keyword, posting face ────────────────────────────────────────────────────────────
    let keyword = LexBm25Segment::open(&lex_seg).expect("own segment"); // the same LXS3 segment: one index, prefix membership

    // ── arm 3: vector, MRL over the sigma-cell lift ─────────────────────────────────────────────
    let rows: Vec<(u64, Vec<f32>, usize)> = corpus
        .iter()
        .enumerate()
        .map(|(i, (_, t))| (i as u64, embed(t, dim), i))
        .collect();
    let vector = MrlIndex::new(rows, MrlProfile::default_with_dim(prefix), Metric::Cosine)
        .expect("mrl index");

    // Per-query evidence: the three arms' lists and the exact truth.
    let mut records: Vec<(Vec<u64>, Vec<u64>, Vec<u64>, Vec<u64>)> = Vec::new();
    for q in &queries {
        let truth: Vec<u64> = corpus
            .iter()
            .enumerate()
            .filter(|(_, (_, t))| t.contains(q.as_str()))
            .map(|(i, _)| i as u64)
            .collect();
        if truth.is_empty() {
            continue;
        }
        let terms: Vec<String> = q
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|t| !t.is_empty())
            .map(|t| t.to_lowercase())
            .collect();
        let term_refs: Vec<&str> = terms.iter().map(String::as_str).collect();
        let lex_ids: Vec<u64> = match lexical.search(&term_refs, SearchMode::Union, TopK::Hits(K)) {
            Ok(SearchOutput::Hits(h)) => h.into_iter().map(|(id, _)| id).collect(),
            _ => Vec::new(),
        };
        let mut kw_ids: Vec<u64> = Vec::new();
        for t in &terms {
            for id in keyword.prefix_ids(t) {
                if !kw_ids.contains(&id) {
                    kw_ids.push(id);
                }
            }
            if kw_ids.len() >= K {
                break;
            }
        }
        kw_ids.truncate(K);
        let qv = embed(q, dim);
        let vec_ids: Vec<u64> = vector.search(&qv, K).0.iter().map(|h| h.id).collect();
        records.push((truth, lex_ids, kw_ids, vec_ids));
    }

    // Train/test by query: weights are derived on the first half and evaluated on the second, so
    // the weighted arm is not scored on the queries that chose its weights.
    let split = records.len() / 2;
    let (train, test) = records.split_at(split);
    let mean_mrr = |arm: usize| -> f64 {
        let n = train.len().max(1) as f64;
        train
            .iter()
            .map(|r| {
                let list = match arm {
                    0 => &r.1,
                    1 => &r.2,
                    _ => &r.3,
                };
                mrr(list, &r.0)
            })
            .sum::<f64>()
            / n
    };
    let (w_lex, w_kw, w_vec) = (mean_mrr(0), mean_mrr(1), mean_mrr(2));

    let mut row =
        |name: &str, f: &dyn Fn(&(Vec<u64>, Vec<u64>, Vec<u64>, Vec<u64>)) -> Vec<u64>| {
            let (mut h, mut r, mut m) = (0.0, 0.0, 0.0);
            for rec in test {
                let ranked = f(rec);
                h += hit(&ranked, &rec.0);
                r += recall(&ranked, &rec.0);
                m += mrr(&ranked, &rec.0);
            }
            let n = test.len().max(1) as f64;
            println!(
                "{{\"arm\":\"{name}\",\"hit_at_10\":{:.4},\"recall_at_10\":{:.4},\"mrr\":{:.4}}},",
                h / n,
                r / n,
                m / n
            );
        };
    println!(
        "{{\"corpus\":\"real_files\",\"chunks\":{},\"test_queries\":{},\"k\":{K},\"prefix\":{prefix},",
        corpus.len(),
        test.len()
    );
    println!(
        "\"weights_from_train\":{{\"lexical\":{w_lex:.4},\"keyword\":{w_kw:.4},\"vector\":{w_vec:.4}}},\"arms\":["
    );
    row("lexical_bm25_lxs3", &|r| r.1.clone());
    row("keyword_posting_prefix", &|r| r.2.clone());
    row("vector_mrl_sigma_cell", &|r| r.3.clone());
    row("fused_rrf_equal", &|r| {
        rrf(&[&r.1, &r.2, &r.3], 60.0)
            .into_iter()
            .take(K)
            .map(|(id, _)| id)
            .collect()
    });
    row("fused_rrf_weighted", &|r| {
        rrf_weighted(
            &[
                (w_lex as f32, &r.1),
                (w_kw as f32, &r.2),
                (w_vec as f32, &r.3),
            ],
            60.0,
        )
        .into_iter()
        .take(K)
        .map(|(id, _)| id)
        .collect()
    });
    println!("]}}");
    let _ = &mut row;
}

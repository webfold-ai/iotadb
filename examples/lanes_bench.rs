//! `lanes_bench` — the retrieval lane table: lexical, dense (MRL), hybrid (RRF), ontology.
//!
//! One corpus, one query set, one JSON. Every lane is measured the same way, so the
//! numbers are comparable: build time, bytes on disk (or in memory), per-query p50/p95
//! latency, and recall@10 against the same ground truth.
//!
//! # Why one corpus with COMPLEMENTARY ground truths
//!
//! A hybrid lane is only interesting when the two lanes disagree. So every document
//! carries two independent topics:
//!
//! * a **lexical topic** (`lex{0..LEX_TOPICS}`), which is the only word that appears
//!   in the document's text — so BM25 finds it and only it;
//! * a **semantic topic** (`sem{0..SEM_TOPICS}`), encoded as a unit signal on one
//!   coordinate of the document's vector — so the dense lane finds it and only it.
//!
//! A query asks for one of each. The relevant set is therefore the UNION, which is
//! larger than the top-10 window, so a lane that only ever returns one topic cannot
//! cover it and the hybrid's advantage is measurable rather than asserted.
//!
//! # Recall
//!
//! `recall@10 = |relevant ∩ top10| / min(10, |relevant|)` — the share of the slots the
//! retriever could have filled that it did fill. Not whole-web recall; the relevant
//! set is the union of the two topics' documents.
//!
//! # The controls
//!
//! `--control raw-sum` fuses the two lanes by SUMMING their raw scores instead of by
//! reciprocal rank. That is the mistake the roadmap calls out ("do not directly
//! compare arbitrary provider scores"), and the control measures it: the two fusion
//! rules produce different rankings, and the report prints both.
//!
//! # The cost model
//!
//! The report also projects each lane's storage onto two corpus sizes: a one-million
//! document own-crawl corpus, and a 25.2-million-document Australian corpus (the
//! FineWeb-AU scale). Bytes are measured, not guessed; the projection is arithmetic
//! on the measured bytes.
//!
//! # Usage
//!
//! ```text
//! cargo run --release --example lanes_bench -- [--rows 5000] [--queries 200]
//!                                                [--dim 768] [--trunc 16,64,256]
//!                                                [--control raw-sum|none]
//!                                                [--ontology-rows 2000]
//! ```

use iotadb::lex_bm25::{Bm25Index, Bm25Searcher, LexBm25Segment, SearchMode, SearchOutput, TopK};
use iotadb::mrl::{MrlIndex, MrlProfile};
use iotadb::vector::{CodeBits, Metric};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

/// How many documents share one lexical topic. Eight is fewer than the top-10
/// window on purpose: a lane that can only see one topic cannot fill the window
/// with relevant documents, so the hybrid's advantage is measurable rather than
/// asserted.
const LEX_GROUP: u64 = 8;
/// How many distinct semantic topics the corpus has. The topic's signal sits on
/// the vector coordinate with the same number, so a 16-dimension MRL prefix sees
/// only a quarter of them - which is the point of measuring every truncation.
const SEM_TOPICS: u64 = 64;
/// How many documents share one semantic topic (the topic's members are spread
/// `SEM_TOPICS` apart, so they are far apart in the lexical grouping too).
const SEM_GROUP: u64 = 8;
/// The reciprocal-rank-fusion constant (Cormack et al. 2009) — the same value
/// `webfold::search::consensus` uses, so the two implementations agree.
const RRF_K: f64 = 60.0;

#[derive(Debug)]
struct Args {
    rows: usize,
    queries: usize,
    dim: usize,
    truncations: Vec<usize>,
    ontology_rows: usize,
    control: String,
}

impl Args {
    fn parse() -> Self {
        let mut args = Args {
            rows: 5000,
            queries: 200,
            dim: 768,
            truncations: vec![16, 64, 256],
            ontology_rows: 2000,
            control: "none".to_string(),
        };
        let mut iter = std::env::args().skip(1);
        while let Some(a) = iter.next() {
            match a.as_str() {
                "--rows" => args.rows = iter.next().unwrap().parse().unwrap(),
                "--queries" => args.queries = iter.next().unwrap().parse().unwrap(),
                "--dim" => args.dim = iter.next().unwrap().parse().unwrap(),
                "--ontology-rows" => args.ontology_rows = iter.next().unwrap().parse().unwrap(),
                "--control" => args.control = iter.next().unwrap(),
                "--trunc" => {
                    args.truncations = iter
                        .next()
                        .unwrap()
                        .split(',')
                        .map(|s| s.parse().unwrap())
                        .collect()
                }
                other => panic!("unknown arg: {}", other),
            }
        }
        args
    }
}

/// A deterministic 64-bit splitmix64 stream — the same RNG the existing
/// `vector::tests` and `examples/mrl_bench.rs` use, so a corpus is reproducible.
fn splitmix(mut s: u64) -> impl FnMut() -> f32 {
    move || {
        s = s.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z = z ^ (z >> 31);
        ((z >> 40) as f32 / (1u32 << 24) as f32) - 1.0
    }
}

/// The document text: its lexical topic word, a few filler words, and its title.
///
/// The lexical topic is the group of eight consecutive documents the document
/// belongs to, so the word appears in exactly eight documents and nowhere else.
fn doc_text(i: u64) -> String {
    let lex = i / LEX_GROUP;
    let filler = [
        "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
    ];
    let mut s = format!("document {i} about lex{lex} on the topic of australian public data");
    for (k, f) in filler.iter().enumerate() {
        if (i + k as u64).is_multiple_of(5) {
            s.push(' ');
            s.push_str(f);
        }
    }
    s
}

/// The semantic topic of a document, or `None` for the documents that carry no
/// semantic signal at all (the rest of the corpus is noise for the dense lane).
fn sem_topic(i: u64) -> Option<u64> {
    if i < SEM_TOPICS * SEM_GROUP {
        Some(i % SEM_TOPICS)
    } else {
        None
    }
}

/// The document vector: a unit signal on the semantic topic's coordinate, plus noise.
fn doc_vector(i: u64, dim: usize, rng: &mut impl FnMut() -> f32) -> Vec<f32> {
    let mut v = vec![0.0f32; dim];
    if let Some(sem) = sem_topic(i) {
        v[(sem % dim as u64) as usize] = 1.0;
    }
    for x in v.iter_mut() {
        *x += 0.1 * rng();
    }
    v
}

/// The query: one lexical topic, one semantic topic, distinct from each other.
fn query_terms(q: u64, rows: u64) -> Vec<String> {
    let lex = (q * 7 + 3) % (rows / LEX_GROUP).max(1);
    vec![format!("lex{lex}")]
}

fn query_vector(q: u64, dim: usize, rng: &mut impl FnMut() -> f32) -> Vec<f32> {
    let sem = (q * 13 + 5) % SEM_TOPICS;
    let mut v = vec![0.0f32; dim];
    v[(sem % dim as u64) as usize] = 1.0;
    for x in v.iter_mut() {
        *x += 0.1 * rng();
    }
    v
}

/// The ground truth: every document that carries either topic of the query.
fn relevant(q: u64, rows: u64) -> BTreeSet<u64> {
    let lex = (q * 7 + 3) % (rows / LEX_GROUP).max(1);
    let sem = (q * 13 + 5) % SEM_TOPICS;
    let mut out = BTreeSet::new();
    for i in 0..rows {
        if i / LEX_GROUP == lex || sem_topic(i) == Some(sem) {
            out.insert(i);
        }
    }
    out
}

fn percentile(values: &mut [f64], p: f64) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(|a, b| a.total_cmp(b));
    let idx = ((values.len() - 1) as f64 * p).round() as usize;
    values[idx]
}

/// Reciprocal rank fusion over ranked lists. `lanes` is one ranked list per lane; the
/// fused score of a document is the sum of `1 / (k + rank)` over the lanes it appears
/// in. A document missing from a lane contributes nothing from that lane.
fn rrf(lanes: &[Vec<u64>], k: f64) -> Vec<u64> {
    let mut scores: BTreeMap<u64, f64> = BTreeMap::new();
    for lane in lanes {
        for (rank, id) in lane.iter().enumerate() {
            *scores.entry(*id).or_insert(0.0) += 1.0 / (k + (rank + 1) as f64);
        }
    }
    let mut v: Vec<(u64, f64)> = scores.into_iter().collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    v.into_iter().map(|(id, _)| id).collect()
}

/// The other fusion: sum the raw scores. This is the mistake the roadmap names; it is
/// here so the control can measure what it costs.
fn raw_sum(lanes: &[Vec<(u64, f32)>]) -> Vec<u64> {
    let mut scores: BTreeMap<u64, f64> = BTreeMap::new();
    for lane in lanes {
        for (id, score) in lane {
            *scores.entry(*id).or_insert(0.0) += f64::from(*score);
        }
    }
    let mut v: Vec<(u64, f64)> = scores.into_iter().collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    v.into_iter().map(|(id, _)| id).collect()
}

fn recall_at_10(top: &[u64], rel: &BTreeSet<u64>) -> f64 {
    if rel.is_empty() {
        return 1.0;
    }
    let denom = rel.len().min(10) as f64;
    let hit = top.iter().take(10).filter(|id| rel.contains(id)).count() as f64;
    hit / denom
}

fn main() {
    let args = Args::parse();
    let rows = args.rows;
    let rows_u64 = rows as u64;

    // ---- the corpus -------------------------------------------------------
    let mut rng = splitmix(0x5EED5EED);
    let texts: Vec<String> = (0..rows_u64).map(doc_text).collect();
    let vectors: Vec<Vec<f32>> = (0..rows_u64)
        .map(|i| doc_vector(i, args.dim, &mut rng))
        .collect();

    // ---- the lexical lane -------------------------------------------------
    let t = Instant::now();
    let bm25 = Bm25Index::build(
        texts
            .iter()
            .enumerate()
            .map(|(i, s)| (i as u64, s.as_str())),
    );
    let lex_build_ms = t.elapsed().as_secs_f64() * 1000.0;
    let lex_bytes = bm25.segment_bytes().len();
    let lex_bytes_on_disk = bm25.segment_bytes();
    let seg = LexBm25Segment::open(&lex_bytes_on_disk).expect("LXS3 segment must open");
    let searcher = Bm25Searcher::new(vec![seg]);

    let mut lex_lat: Vec<f64> = Vec::with_capacity(args.queries);
    let mut lex_recall = 0.0f64;
    let mut lex_hits: Vec<Vec<(u64, f32)>> = Vec::with_capacity(args.queries);
    for q in 0..args.queries as u64 {
        let terms = query_terms(q, rows_u64);
        let borrowed: Vec<&str> = terms.iter().map(|s| s.as_str()).collect();
        let t = Instant::now();
        let out = searcher
            .search(&borrowed, SearchMode::Union, TopK::Hits(100))
            .expect("BM25 search must not fail");
        lex_lat.push(t.elapsed().as_secs_f64() * 1000.0);
        let hits = match out {
            SearchOutput::Hits(h) => h,
            _ => Vec::new(),
        };
        let ids: Vec<u64> = hits.iter().map(|(id, _)| *id).collect();
        lex_recall += recall_at_10(&ids, &relevant(q, rows_u64));
        lex_hits.push(hits);
    }
    let lex_recall = lex_recall / args.queries as f64;
    let mut lex_lat_sorted = lex_lat.clone();
    let lex_p50 = percentile(&mut lex_lat_sorted, 0.50);
    let lex_p95 = percentile(&mut lex_lat_sorted, 0.95);

    // ---- the dense lane (MRL) --------------------------------------------
    let corpus_for_mrl: Vec<(u64, Vec<f32>, ())> = vectors
        .iter()
        .enumerate()
        .map(|(i, v)| (i as u64, v.clone(), ()))
        .collect();

    /// One dense lane: dim, codes per doc, postings, and four timings in ms.
    type DenseLane = (
        usize,
        Vec<Vec<u64>>,
        Vec<Vec<(u64, f32)>>,
        f64,
        f64,
        f64,
        f64,
    );
    let mut dense_lanes: Vec<DenseLane> = Vec::new();
    let mut dense_bytes = Vec::new();
    for &prefix_dim in &args.truncations {
        if prefix_dim > args.dim {
            continue;
        }
        let profile = MrlProfile {
            prefix_dim,
            bits: CodeBits::Four,
            renormalize: true,
            seed: 0xC0FFEE,
        };
        let t = Instant::now();
        let idx = MrlIndex::new(corpus_for_mrl.clone(), profile, Metric::Cosine)
            .expect("MrlIndex build must succeed");
        let build_ms = t.elapsed().as_secs_f64() * 1000.0;
        let bytes_per_vec = idx.coarse_bytes_per_vector();
        dense_bytes.push((prefix_dim, bytes_per_vec, build_ms));

        let mut lat: Vec<f64> = Vec::with_capacity(args.queries);
        let mut rec = 0.0f64;
        let mut ranked: Vec<Vec<u64>> = Vec::with_capacity(args.queries);
        let mut scored: Vec<Vec<(u64, f32)>> = Vec::with_capacity(args.queries);
        for q in 0..args.queries as u64 {
            let mut qrng = splitmix(0xC0DEC0DE ^ q);
            let qv = query_vector(q, args.dim, &mut qrng);
            let t = Instant::now();
            let (hits, report) = idx.search(&qv, 100);
            lat.push(t.elapsed().as_secs_f64() * 1000.0);
            let ids: Vec<u64> = hits.iter().map(|h| h.id).collect();
            rec += recall_at_10(&ids, &relevant(q, rows_u64));
            ranked.push(ids);
            scored.push(hits.iter().map(|h| (h.id, h.score)).collect());
            let _ = report;
        }
        let rec = rec / args.queries as f64;
        let mut lat_sorted = lat.clone();
        let p50 = percentile(&mut lat_sorted, 0.50);
        let p95 = percentile(&mut lat_sorted, 0.95);
        dense_lanes.push((prefix_dim, ranked, scored, rec, p50, p95, build_ms));
    }

    // ---- the hybrid lane (RRF over lexical + dense), one per truncation ----
    // The hybrid is measured for EVERY dense truncation: the dense lane's
    // contribution depends on how much of the semantic signal the prefix can see,
    // so the hybrid's recall is a function of the truncation too.
    let mut hybrids: Vec<(usize, f64, f64, f64, f64, f64)> = Vec::new(); // (dim, recall, p50, p95, rawsum_recall, rawsum_p50)
    for (prefix_dim, ranked, scored, _, _, _, _) in &dense_lanes {
        let mut lat: Vec<f64> = Vec::with_capacity(args.queries);
        let mut rec = 0.0f64;
        let mut raw_rec = 0.0f64;
        let mut raw_lat: Vec<f64> = Vec::with_capacity(args.queries);
        for q in 0..args.queries as u64 {
            let t = Instant::now();
            let lex_ids: Vec<u64> = lex_hits[q as usize].iter().map(|(id, _)| *id).collect();
            let dense_ids = ranked[q as usize].clone();
            let fused = rrf(&[lex_ids, dense_ids], RRF_K);
            lat.push(t.elapsed().as_secs_f64() * 1000.0);
            rec += recall_at_10(&fused, &relevant(q, rows_u64));
            // The control: the same two lanes, fused by summing raw scores.
            let t = Instant::now();
            let raw = raw_sum(&[lex_hits[q as usize].clone(), scored[q as usize].clone()]);
            raw_lat.push(t.elapsed().as_secs_f64() * 1000.0);
            raw_rec += recall_at_10(&raw, &relevant(q, rows_u64));
        }
        let rec = rec / args.queries as f64;
        let raw_rec = raw_rec / args.queries as f64;
        let mut lat_sorted = lat.clone();
        let p50 = percentile(&mut lat_sorted, 0.50);
        let p95 = percentile(&mut lat_sorted, 0.95);
        let mut raw_sorted = raw_lat.clone();
        let raw_p50 = percentile(&mut raw_sorted, 0.50);
        hybrids.push((*prefix_dim, rec, p50, p95, raw_rec, raw_p50));
    }

    // ---- the ontology lane ------------------------------------------------
    let t = Instant::now();
    let mut store = iotadb::OntologyStore::with_ontology_defaults();
    for i in 0..args.ontology_rows as u64 {
        let id = format!("doc-{i}");
        let text = doc_text(i);
        store.put_row("document", &id, &text);
        store.index_name(&format!("lex{}", i / LEX_GROUP), "document", &id);
    }
    let ontology_build_ms = t.elapsed().as_secs_f64() * 1000.0;
    let dir = std::env::temp_dir().join(format!("lanes-bench-ontology-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let t = Instant::now();
    let seal = iotadb::seal_to_dir(&store, &dir);
    let ontology_seal_ms = t.elapsed().as_secs_f64() * 1000.0;
    let ontology_bytes = dir_bytes(&dir);
    let mut ontology_lat: Vec<f64> = Vec::with_capacity(args.queries);
    for q in 0..args.queries as u64 {
        let token = format!(
            "lex{}",
            (q * 7 + 3) % (args.ontology_rows as u64 / LEX_GROUP).max(1)
        );
        let t = Instant::now();
        let hits = store.search_by_token("document", &token);
        ontology_lat.push(t.elapsed().as_secs_f64() * 1000.0);
        std::hint::black_box(hits.len());
    }
    let _ = seal;
    let mut ontology_lat_sorted = ontology_lat.clone();
    let onto_p50 = percentile(&mut ontology_lat_sorted, 0.50);
    let onto_p95 = percentile(&mut ontology_lat_sorted, 0.95);
    let _ = std::fs::remove_dir_all(&dir);

    // ---- the report -------------------------------------------------------
    // The storage projection: measured bytes per document, times the corpus size.
    const OWN_CRAWL_DOCS: u64 = 1_000_000;
    const AU_CORPUS_DOCS: u64 = 25_200_000; // FineWeb AU 15BT scale
    let lex_bpd = lex_bytes as f64 / rows as f64;
    println!(
        "{{\"corpus\":\"lane_bench_v1\",\"rows\":{},\"queries\":{},\"dim\":{},\"control\":\"{}\",",
        rows, args.queries, args.dim, args.control
    );
    println!("\"lanes\":[");
    println!(
        "{{\"lane\":\"lexical\",\"impl\":\"LXS3 BM25\",\"build_ms\":{:.3},\"bytes\":{},\"bytes_per_doc\":{:.1},\
         \"p50_ms\":{:.4},\"p95_ms\":{:.4},\"recall_at_10\":{:.4},\
         \"projected_gb_own_crawl\":{:.3},\"projected_gb_au_corpus\":{:.3}}},",
        lex_build_ms,
        lex_bytes,
        lex_bpd,
        lex_p50,
        lex_p95,
        lex_recall,
        lex_bpd * OWN_CRAWL_DOCS as f64 / 1e9,
        lex_bpd * AU_CORPUS_DOCS as f64 / 1e9,
    );
    for (prefix_dim, ranked, _, rec, p50, p95, build_ms) in &dense_lanes {
        let bytes_per_vec = dense_bytes
            .iter()
            .find(|(d, _, _)| d == prefix_dim)
            .map(|(_, b, _)| *b)
            .unwrap_or(0);
        let total_bytes = bytes_per_vec * rows;
        let bpd = total_bytes as f64 / rows as f64;
        println!(
            "{{\"lane\":\"dense-mrl-{}\",\"impl\":\"MRL coarse+fine\",\"build_ms\":{:.3},\"bytes\":{},\
             \"bytes_per_doc\":{:.1},\"p50_ms\":{:.4},\"p95_ms\":{:.4},\"recall_at_10\":{:.4},\
             \"projected_gb_own_crawl\":{:.3},\"projected_gb_au_corpus\":{:.3}}},",
            prefix_dim,
            build_ms,
            total_bytes,
            bpd,
            p50,
            p95,
            rec,
            bpd * OWN_CRAWL_DOCS as f64 / 1e9,
            bpd * AU_CORPUS_DOCS as f64 / 1e9,
        );
        let _ = ranked;
    }
    for (prefix_dim, rec, p50, p95, raw_rec, raw_p50) in &hybrids {
        let dense_bytes_for = dense_bytes
            .iter()
            .find(|(d, _, _)| d == prefix_dim)
            .map(|(_, b, _)| *b)
            .unwrap_or(0);
        let hybrid_bytes = lex_bytes + dense_bytes_for * rows;
        let hybrid_bpd = hybrid_bytes as f64 / rows as f64;
        let dense_build = dense_lanes
            .iter()
            .find(|l| l.0 == *prefix_dim)
            .map(|l| l.6)
            .unwrap_or(0.0);
        println!(
            "{{\"lane\":\"hybrid-rrf-mrl-{}\",\"impl\":\"RRF(k=60) over lexical + dense-mrl-{}\",\
             \"build_ms\":{:.3},\"bytes\":{},\"bytes_per_doc\":{:.1},\"p50_ms\":{:.4},\
             \"p95_ms\":{:.4},\"recall_at_10\":{:.4},\"projected_gb_own_crawl\":{:.3},\
             \"projected_gb_au_corpus\":{:.3}}},",
            prefix_dim,
            prefix_dim,
            lex_build_ms + dense_build,
            hybrid_bytes,
            hybrid_bpd,
            p50,
            p95,
            rec,
            hybrid_bpd * OWN_CRAWL_DOCS as f64 / 1e9,
            hybrid_bpd * AU_CORPUS_DOCS as f64 / 1e9,
        );
        println!(
            "{{\"lane\":\"hybrid-raw-sum-mrl-{}\",\"impl\":\"CONTROL: raw-score sum over the \
             same two lanes\",\"bytes\":{},\"p50_ms\":{:.4},\"recall_at_10\":{:.4},\
             \"delta_vs_rrf\":{:.4}}},",
            prefix_dim,
            hybrid_bytes,
            raw_p50,
            raw_rec,
            rec - raw_rec,
        );
    }
    println!(
        "{{\"lane\":\"ontology\",\"impl\":\"Lorelake row+name-index\",\"build_ms\":{:.3},\"seal_ms\":{:.3},\
         \"bytes\":{},\"bytes_per_doc\":{:.1},\"p50_ms\":{:.4},\"p95_ms\":{:.4},\"recall_at_10\":null,\
         \"projected_gb_own_crawl\":null,\"projected_gb_au_corpus\":null}}",
        ontology_build_ms,
        ontology_seal_ms,
        ontology_bytes,
        ontology_bytes as f64 / args.ontology_rows.max(1) as f64,
        onto_p50,
        onto_p95,
    );
    println!("],");
    let best_hybrid = hybrids.iter().max_by(|a, b| a.1.total_cmp(&b.1));
    println!(
        "\"controls\":{{\"best_hybrid\":{},\"note\":\"raw-sum is the mistake the roadmap \
         names: the two lanes' scores are not comparable, so summing them ranks \
         differently; the per-lane delta is printed with each hybrid lane\"}},",
        best_hybrid
            .map(|(d, rec, p50, p95, raw_rec, raw_p50)| {
                format!(
                    "{{\"mrl_dim\":{},\"rrf_recall_at_10\":{:.4},\"rrf_p50_ms\":{:.4},\
                     \"rrf_p95_ms\":{:.4},\"raw_sum_recall_at_10\":{:.4},\
                     \"raw_sum_p50_ms\":{:.4},\"delta\":{:.4}}}",
                    d,
                    rec,
                    p50,
                    p95,
                    raw_rec,
                    raw_p50,
                    rec - raw_rec
                )
            })
            .unwrap_or_else(|| "null".to_string()),
    );
    println!(
        "\"corpus_scales\":{{\"own_crawl_docs\":{},\"au_corpus_docs\":{},\"au_corpus_note\":\
         \"FineWeb AU 15BT scale (25.2M documents, 643634 .au hosts)\"}},",
        OWN_CRAWL_DOCS, AU_CORPUS_DOCS
    );
    println!("\"rrf_k\":{}}}", RRF_K);
}

fn dir_bytes(dir: &std::path::Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}

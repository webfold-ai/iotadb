//! Item 183 / owner rule R24: the labelled held-out evaluation behind the memory tokenizer merge.
//!
//! No labelled memory-retrieval set ships in the tree (`memorybench` needs an external LongMemEval file), so this
//! builds the smallest honest one from an existing corpus, a directory of Markdown documents (the repository's own
//! `docs/`, `README.md`, `AGENTS.md`, exported at a pinned commit with `git archive`):
//!
//! * **source / session** = one file. Held-out = files whose FNV-1a name hash is 0 mod 3; the rest are the train split
//!   (reported as a sanity check, nothing is tuned on either).
//! * **positive case** = a section: the question is its heading, the gold record is its body (heading removed, so the
//!   match has to come from content words), `evidence` is the gold record's source id.
//! * **negatives** = every other section of the same file plus every section of the next five files (other sources).
//! * baseline on the same data = a random ranking (expected recall@k = k / records per case).
//!
//! Usage: `cargo run -p iotadb --example memory_tokenizer_eval -- <corpus dir>`. The metrics come from the crate's own
//! `memory::evaluate`; run it at base and at head with the same corpus directory and compare.

use iotadb::memory::{evaluate, BenchmarkCase, FusionModel, MemoryRecord};
use std::path::{Path, PathBuf};

fn fnv(s: &str) -> u32 {
    s.bytes().fold(0x811c_9dc5u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

fn md_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for p in entries {
        if p.is_dir() {
            md_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "md") {
            out.push(p);
        }
    }
}

/// `(heading, body)` for every section with a real body.
fn sections(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut head: Option<String> = None;
    let mut body = String::new();
    let flush = |head: &mut Option<String>, body: &mut String, out: &mut Vec<(String, String)>| {
        if let Some(h) = head.take() {
            let b = body.trim().to_string();
            if b.chars().count() >= 200 && h.split_whitespace().count() >= 2 {
                out.push((h, b));
            }
        }
        body.clear();
    };
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
        }
        if !in_fence && line.starts_with('#') {
            flush(&mut head, &mut body, &mut out);
            let h: String = line
                .trim_start_matches('#')
                .chars()
                .filter(|c| !matches!(c, '`' | '*' | '_'))
                .collect::<String>()
                .trim()
                .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ' ')
                .to_string();
            head = Some(h);
        } else {
            body.push_str(line);
            body.push('\n');
        }
    }
    flush(&mut head, &mut body, &mut out);
    out
}

fn main() {
    let dir = std::env::args()
        .nth(1)
        .expect("usage: memory_tokenizer_eval <corpus dir>");
    let mut files = Vec::new();
    md_files(Path::new(&dir), &mut files);
    let docs: Vec<(String, Vec<(String, String)>)> = files
        .iter()
        .map(|p| {
            (
                p.strip_prefix(&dir)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .into_owned(),
                sections(&std::fs::read_to_string(p).unwrap_or_default()),
            )
        })
        .filter(|(_, s)| s.len() >= 2)
        .collect();
    let mut train: Vec<BenchmarkCase> = Vec::new();
    let mut held: Vec<BenchmarkCase> = Vec::new();
    for (fi, (name, secs)) in docs.iter().enumerate() {
        let mut pool: Vec<(String, &str)> = secs
            .iter()
            .enumerate()
            .map(|(i, (_, b))| (format!("{name}#{i}"), b.as_str()))
            .collect();
        for d in 1..=5 {
            let (other, osecs) = &docs[(fi + d) % docs.len()];
            if other != name {
                pool.extend(
                    osecs
                        .iter()
                        .enumerate()
                        .map(|(i, (_, b))| (format!("{other}#{i}"), b.as_str())),
                );
            }
        }
        let memories: Vec<MemoryRecord> = pool
            .iter()
            .enumerate()
            .map(|(i, (sid, text))| {
                MemoryRecord::from_text(i, 0, i, Some(sid.clone()), false, *text)
            })
            .collect();
        for (si, (heading, body)) in secs.iter().enumerate() {
            let answer = body
                .split_whitespace()
                .take(8)
                .collect::<Vec<_>>()
                .join(" ");
            let case = BenchmarkCase {
                question: heading.clone(),
                answer,
                evidence: vec![format!("{name}#{si}")],
                memories: memories.clone(),
                question_session: 0,
                group_id: fi as u64,
            };
            if fnv(name).is_multiple_of(3) {
                held.push(case)
            } else {
                train.push(case)
            }
        }
    }
    let fusion = FusionModel::default();
    // The ridge span scorer (`spanscore`, where one of the idf forms lives): fit on the first 70 % of the cases (files are
    // in sorted order, so this is a source split except for the one file at the boundary), scored on the rest.
    {
        let mut all: Vec<BenchmarkCase> = train.clone();
        all.extend(held.iter().cloned());
        let (tr, he, f1) = iotadb::memory::spanscore::evaluate(&all, 5, &fusion, 0.7);
        println!("spanscore k=5 cases={} train_supported={tr:.4} heldout_supported={he:.4} heldout_f1={f1:.4}", all.len());
    }
    // The posting face as the memory tools use it (Orca item 192): each case's records go into a PostingStore table and the
    // question is a BM25 `or` query; a hit is the gold record in the top k. Same cases and split as `evaluate` above.
    for (label, cases) in [("held_out", &held), ("train", &train)] {
        for k in [1usize, 5, 10] {
            let (mut hit, mut times) = (0usize, Vec::new());
            for c in cases {
                let mut store = iotadb::posting_durable::PostingStore::ephemeral();
                let docs: Vec<iotadb::posting_durable::PostingDoc> = c
                    .memories
                    .iter()
                    .enumerate()
                    .map(|(i, m)| iotadb::posting_durable::PostingDoc {
                        id: i as u64,
                        text: m.text.clone(),
                        payload: m.source_id.clone().unwrap_or_default(),
                    })
                    .collect();
                store.upsert("m", docs).unwrap();
                let _ = store.bm25("m", &c.question, k, false); // builds the cached segment
                let t = std::time::Instant::now();
                let hits = store
                    .bm25("m", &c.question, k, false)
                    .and_then(Result::ok)
                    .unwrap_or_default();
                times.push(t.elapsed().as_secs_f64() * 1e6);
                if hits.iter().any(|h| c.evidence.contains(&h.payload)) {
                    hit += 1;
                }
            }
            times.sort_by(f64::total_cmp);
            println!(
                "posting_bm25 {label} k={k} cases={} evidence_recall={:.4} query_us_median={:.1}",
                cases.len(),
                hit as f64 / cases.len().max(1) as f64,
                times.get(times.len() / 2).copied().unwrap_or(0.0)
            );
        }
    }
    println!(
        "corpus_files={} sources_with_cases={}",
        files.len(),
        docs.len()
    );
    for (label, cases) in [("held_out", &held), ("train", &train)] {
        let mean_records = cases.iter().map(|c| c.memories.len()).sum::<usize>() as f64
            / cases.len().max(1) as f64;
        for k in [1usize, 5, 10] {
            let mut times = Vec::new();
            let mut r = evaluate(cases, k, &fusion);
            for _ in 0..4 {
                let t = evaluate(cases, k, &fusion);
                times.push(t.search_time.as_secs_f64() * 1e6);
            }
            times.push(r.search_time.as_secs_f64() * 1e6);
            times.sort_by(f64::total_cmp);
            r.search_time = std::time::Duration::from_secs_f64(times[times.len() / 2] / 1e6);
            println!(
                "{label} k={k} cases={} sources={} mean_records={mean_records:.1} evidence_recall={:.4} support={:.4} mrr={:.4} random_baseline_recall={:.4} query_us_median={:.1} index_us={:.0}",
                cases.len(),
                cases.iter().map(|c| c.group_id).collect::<std::collections::BTreeSet<_>>().len(),
                r.evidence_recall_at_k,
                r.support_at_k,
                r.mrr,
                (k as f64 / mean_records).min(1.0),
                r.search_time.as_secs_f64() * 1e6,
                r.index_time.as_secs_f64() * 1e6,
            );
        }
    }
}

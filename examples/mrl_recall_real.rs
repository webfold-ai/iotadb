//! `mrl_recall_real` — MRL truncation recall on REAL text, with a real (fixed) lift.
//!
//! `mrl_bench` measures the index's geometry on synthetic Gaussians, and its `--corpus` hook is
//! not wired. This one takes a directory, chunks it, embeds every chunk with a deterministic
//! hashed char-4gram lift, and asks REAL questions — identifiers taken from the corpus itself —
//! so the recall number is about documents and queries that exist, not about a Gaussian.
//!
//! The lift is the point of a fixed-type lift (`FACE-2`): no gradient, no model, one pass. It is
//! NOT semantic, so the number below is the index's truncation recall on real vectors — a
//! semantic lift changes the vectors, not the truncation contract.
//!
//! Usage:  cargo run --release --example mrl_recall_real -- <dir> [--dim 256] [--queries 100]
//! Output: one JSON line per prefix, recall@10 against the exact full-dim read.

use std::path::{Path, PathBuf};

use iotadb::mrl::{MrlIndex, MrlProfile};
use iotadb::vector::{Metric, ReadMode, VectorCollection};

const LINES_PER_CHUNK: usize = 40;

/// Hashed char-4gram vector: deterministic, allocation-light, one pass over the text.
fn embed(text: &str, dim: usize) -> Vec<f32> {
    let bytes = text.as_bytes();
    let mut v = vec![0.0f32; dim];
    if bytes.len() >= 4 {
        for w in bytes.windows(4) {
            let mut h: u64 = 0xcbf2_9ce4_8422_2325;
            for b in w {
                h ^= u64::from(*b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            v[(h % dim as u64) as usize] += 1.0;
        }
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

fn files(root: &Path) -> Vec<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    let mut out = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for e in entries.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let p = e.path();
            if ft.is_dir() {
                let name = e.file_name();
                let name = name.to_string_lossy();
                if !matches!(name.as_ref(), "target" | ".git" | "node_modules") {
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

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let root = PathBuf::from(args.first().expect("usage: mrl_recall_real <dir> [--dim N] [--queries N]"));
    let flag = |name: &str, default: usize| -> usize {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let dim = flag("--dim", 256);
    let n_queries = flag("--queries", 100);

    // Real corpus: chunks of real files.
    let mut rows: Vec<(u64, Vec<f32>, String)> = Vec::new();
    for path in files(&root) {
        let Ok(text) = std::fs::read_to_string(&path) else { continue };
        let lines: Vec<&str> = text.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            let end = (i + LINES_PER_CHUNK).min(lines.len());
            let body = lines[i..end].join("\n");
            if body.trim().len() > 32 {
                let id = rows.len() as u64;
                rows.push((id, embed(&body, dim), body));
            }
            i += LINES_PER_CHUNK;
        }
    }
    if rows.len() < 50 {
        eprintln!("corpus too small: {} chunks", rows.len());
        return;
    }

    // Real queries: identifiers that actually appear, sampled evenly across the corpus.
    let mut queries: Vec<String> = Vec::new();
    let step = (rows.len() / n_queries).max(1);
    for r in rows.iter().step_by(step) {
        let ident = r
            .2
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .find(|t| t.len() > 6 && t.chars().any(|c| c.is_alphabetic()))
            .map(|t| t.to_string());
        if let Some(q) = ident {
            queries.push(q);
        }
        if queries.len() >= n_queries {
            break;
        }
    }
    let qvecs: Vec<Vec<f32>> = queries.iter().map(|q| embed(q, dim)).collect();

    // The exact baseline: brute force on the full dimension.
    let mut exact = VectorCollection::new(Metric::Cosine);
    for (id, v, payload) in &rows {
        exact.put(*id, v.clone(), payload.clone());
    }
    let k = 10usize;
    let truth: Vec<Vec<u64>> = qvecs
        .iter()
        .map(|q| exact.filtered_nearest(q, k, ReadMode::Exact, |_| true).iter().map(|h| h.id).collect())
        .collect();

    println!(
        "{{\"corpus\":\"real_files\",\"dim\":{},\"chunks\":{},\"queries\":{},\"runs\":[",
        dim,
        rows.len(),
        qvecs.len()
    );
    let mut first = true;
    for prefix in [16usize, 64, 128, dim] {
        if prefix > dim {
            continue;
        }
        let profile = MrlProfile::default_with_dim(prefix);
        let idx = MrlIndex::new(rows.clone(), profile, Metric::Cosine).expect("index");
        let mut hits_total = 0usize;
        let mut found = 0usize;
        for (qi, q) in qvecs.iter().enumerate() {
            let (hits, _report) = idx.search(q, k);
            let ids: Vec<u64> = hits.iter().map(|h| h.id).collect();
            for t in &truth[qi] {
                hits_total += 1;
                if ids.contains(t) {
                    found += 1;
                }
            }
        }
        let recall = found as f64 / hits_total.max(1) as f64;
        if !first {
            print!(",");
        }
        first = false;
        print!(
            "{{\"prefix_dim\":{prefix},\"coarse_bytes_per_vector\":{},\"recall_at_10\":{recall:.4}}}",
            idx.coarse_bytes_per_vector()
        );
    }
    println!("]}}");
}

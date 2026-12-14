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

use apeiron::cell::{Cell, Sigma};
use iotadb::mrl::{MrlIndex, MrlProfile};
use iotadb::vector::{Metric, ReadMode, VectorCollection};
use iotadb::Store;

const LINES_PER_CHUNK: usize = 40;

/// The sigma-cell lift: every char-4gram lands in a `Cell<i64>` of `R[x]/(x^2 - sigma)`.
///
/// This is apeiron's trichotomy doing the work a float array cannot: the cell holds **two
/// accumulators** that add componentwise, the readout is the hyperbolic channel `upper = a + b`
/// (a ring map, so shards merge without coordination), and a cell with `norm_form == 0` is a
/// **null cell** — the face's only sanctioned discard, which is exactly the right thing to drop
/// before the vector goes into an index.
fn embed_sigma(text: &str, dim: usize) -> Vec<f32> {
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
            // The sign bit decides the second slot: collisions cancel instead of piling up.
            let sign: i64 = if h >> 63 == 0 { 1 } else { -1 };
            let cur = slots.get(&slot).copied().unwrap_or(Cell::of(0, 0));
            slots.put(slot, Cell::of(cur.a + 1, cur.b + sign));
        }
    }
    let mut v = vec![0.0f32; dim];
    for (slot, cell) in slots.iter() {
        if cell.norm_form(SIGMA) == 0 {
            continue; // null cell: zero norm, annihilates — the discard the face permits
        }
        if let Some(up) = cell.upper(SIGMA) {
            v[*slot as usize] = up as f32;
        }
    }
    normalise(v)
}

fn normalise(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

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
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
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
    let root = PathBuf::from(
        args.first()
            .expect("usage: mrl_recall_real <dir> [--dim N] [--queries N]"),
    );
    let flag = |name: &str, default: usize| -> usize {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let dim = flag("--dim", 256);
    let n_queries = flag("--queries", 100);

    // Real corpus: chunks of real files, and REAL queries (identifiers that occur).
    let chunks = chunk_corpus(&root);
    let mut queries: Vec<String> = Vec::new();
    let step = (chunks.len() / n_queries).max(1);
    for c in chunks.iter().step_by(step) {
        if let Some(q) = c
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .find(|t| t.len() > 6 && t.chars().any(|ch| ch.is_alphabetic()))
        {
            queries.push(q.to_string());
        }
        if queries.len() >= n_queries {
            break;
        }
    }

    const K: usize = 10;
    println!(
        "{{\"corpus\":\"real_files\",\"dim\":{dim},\"chunks\":{},\"queries\":{},\"runs\":[",
        chunks.len(),
        queries.len()
    );
    let mut first_run = true;
    for (lift_name, lift) in [
        ("hashed_4gram", embed as fn(&str, usize) -> Vec<f32>),
        (
            "sigma_cell_hyperbolic",
            embed_sigma as fn(&str, usize) -> Vec<f32>,
        ),
    ] {
        let rows: Vec<(u64, Vec<f32>, String)> = chunks
            .iter()
            .enumerate()
            .map(|(i, c)| (i as u64, lift(c, dim), c.clone()))
            .collect();
        let mut exact = VectorCollection::new(Metric::Cosine);
        for (id, v, payload) in &rows {
            exact.put(*id, v.clone(), payload.clone());
        }
        let truth: Vec<Vec<u64>> = queries
            .iter()
            .map(|q| {
                let qv = lift(q, dim);
                exact
                    .filtered_nearest(&qv, K, ReadMode::Exact, |_| true)
                    .iter()
                    .map(|h| h.id)
                    .collect()
            })
            .collect();

        for prefix in [16usize, 64, 128, dim] {
            if prefix > dim {
                continue;
            }
            let idx = MrlIndex::new(
                rows.clone(),
                MrlProfile::default_with_dim(prefix),
                Metric::Cosine,
            )
            .expect("index");
            let mut found = 0usize;
            let mut total = 0usize;
            for (qi, q) in queries.iter().enumerate() {
                let qv = lift(q, dim);
                let (hits, _) = idx.search(&qv, K);
                let ids: Vec<u64> = hits.iter().map(|h| h.id).collect();
                for t in &truth[qi] {
                    total += 1;
                    if ids.contains(t) {
                        found += 1;
                    }
                }
            }
            if !first_run {
                print!(",");
            }
            first_run = false;
            print!(
                "{{\"lift\":\"{lift_name}\",\"prefix_dim\":{prefix},\"coarse_bytes_per_vector\":{},\"recall_at_10\":{:.4}}}",
                idx.coarse_bytes_per_vector(),
                found as f64 / total.max(1) as f64
            );
        }
    }
    println!("]}}");
}

/// Chunk a directory's Rust/Markdown into 40-line bodies.
fn chunk_corpus(root: &Path) -> Vec<String> {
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
                out.push(body);
            }
            i += LINES_PER_CHUNK;
        }
    }
    out
}

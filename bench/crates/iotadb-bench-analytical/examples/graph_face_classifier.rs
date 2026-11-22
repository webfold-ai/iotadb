//! Tabular.lean graph-face document classifier.
//! Builds a document-feature bipartite graph, runs Web.sweep label propagation,
//! then Consensus dual-engine between hashmap memorize and graph generalize.
//!
//! No neural params. No training. Web.sweep is a closed-form fold.
//!
//! Run: cargo run --release --example tabular_bench -p autofold -- <train.tsv> <test.tsv>

use std::collections::{HashMap, HashSet};
use std::fs;
use std::time::Instant;

fn load_tsv(path: &str) -> Vec<(usize, String)> {
    fs::read_to_string(path)
        .unwrap_or_else(|e| { eprintln!("read {path}: {e}"); std::process::exit(1); })
        .lines().filter_map(|l| {
            let (c, t) = l.split_once('\t')?;
            Some((c.trim().parse().ok()?, t.to_string()))
        }).collect()
}

fn fnv1a32(data: &[u8]) -> u32 {
    let mut h = 0x811c9dc5u32;
    for &b in data { h ^= b as u32; h = h.wrapping_mul(0x01000193); }
    h
}

/// Extract word-hash features from text: each word hashed into n_buckets.
fn word_features(text: &str, n_buckets: usize) -> Vec<f64> {
    let mut counts = vec![0.0f64; n_buckets];
    for word in text.to_lowercase().split_whitespace() {
        if !word.is_empty() {
            let b = (fnv1a32(word.as_bytes()) as usize) % n_buckets;
            counts[b] += 1.0;
        }
    }
    // Normalize to unit vector
    let norm: f64 = counts.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm > 0.0 { for c in &mut counts { *c /= norm; } }
    counts
}

/// Cosine similarity between two feature vectors.
fn cosine_sim(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

/// Web.sweep label propagation for depth steps.
/// Each node's state = weighted avg of its neighbors' states from previous step.
fn web_sweep(
    adjacency: &[Vec<(usize, f64)>],  // node -> [(neighbor, weight)]
    states: &[Vec<f64>],              // node -> [class_0_prob, class_1_prob, ...]
    depth: usize,
) -> Vec<Vec<f64>> {
    let n = states.len();
    let n_classes = states[0].len();
    let mut current = states.to_vec();
    
    for _step in 0..depth {
        let mut next = vec![vec![0.0f64; n_classes]; n];
        for i in 0..n {
            let (mut sum_w, mut sum_weight) = (vec![0.0f64; n_classes], 0.0f64);
            for &(nb, w) in &adjacency[i] {
                for c in 0..n_classes {
                    sum_w[c] += w * current[nb][c];
                }
                sum_weight += w;
            }
            if sum_weight > 0.0 {
                for c in 0..n_classes {
                    next[i][c] = sum_w[c] / sum_weight;
                }
            } else {
                next[i] = current[i].clone(); // isolated node stays
            }
        }
        current = next;
    }
    current
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: tabular-bench <train.tsv> <test.tsv>");
        std::process::exit(1);
    }

    let train = load_tsv(&args[1]);
    let test = load_tsv(&args[2]);
    let max_class = train.iter().map(|(c,_)| *c).max().unwrap_or(0);
    let n_classes = max_class + 1;

    println!("=== Tabular graph-face document classifier ===");
    println!("train={}, test={}, classes={}", train.len(), test.len(), n_classes);

    // Phase 1: Build feature vectors and document graph
    let n_buckets = 1024usize;
    let knn = 15usize; // connect each doc to top-k nearest neighbors
    let sweep_depth = 5usize;

    let t0 = Instant::now();
    let mut all_docs: Vec<(usize, String)> = train.clone();
    all_docs.extend(test.clone());
    let n = all_docs.len();
    let train_n = train.len();

    // Extract features
    let feats: Vec<Vec<f64>> = all_docs.iter().map(|(_, t)| word_features(t, n_buckets)).collect();
    println!("features: {:.3}s", t0.elapsed().as_secs_f64());
    println!("  {} documents, {} dims", n, n_buckets);

    // Build k-NN graph: connect each doc to its top-k most similar neighbors
    let t0 = Instant::now();
    let mut adjacency: Vec<Vec<(usize, f64)>> = Vec::with_capacity(n);
    for i in 0..n {
        let mut sims: Vec<(usize, f64)> = (0..n)
            .filter(|j| *j != i)
            .map(|j| (j, cosine_sim(&feats[i], &feats[j])))
            .collect();
        sims.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        sims.truncate(knn);
        let total: f64 = sims.iter().map(|(_, s)| *s).sum::<f64>().max(1e-10);
        adjacency.push(sims.iter().map(|(j, s)| (*j, s / total)).collect());
    }
    println!("graph: {:.3}s", t0.elapsed().as_secs_f64());
    println!("  k-NN k={knn}, edges per node ~{knn}");

    // Phase 2: Hashmap face (memorize) — exact feature-tuple match
    // For each test doc, find the most similar train doc by cosine, use its class
    let t0 = Instant::now();
    let mut hashmap_correct = 0usize;
    for (test_idx, (true_class, _)) in test.iter().enumerate() {
        let idx = train_n + test_idx;
        let mut best_sim = -1.0f64;
        let mut best_class = 0usize;
        for train_i in 0..train_n {
            let sim = cosine_sim(&feats[idx], &feats[train_i]);
            if sim > best_sim {
                best_sim = sim;
                best_class = train[train_i].0;
            }
        }
        if best_class == *true_class { hashmap_correct += 1; }
    }
    let hashmap_acc = hashmap_correct as f64 / test.len() as f64;
    println!("hashmap face (memorize): {:.3}s", t0.elapsed().as_secs_f64());
    println!("  accuracy={:.4} ({}/{})", hashmap_acc, hashmap_correct, test.len());

    // Phase 3: Graph face (generalize via Web.sweep)
    // Initialize labeled nodes with one-hot class vectors, unlabeled with uniform
    let t0 = Instant::now();
    let mut states = vec![vec![0.0f64; n_classes]; n];
    for i in 0..train_n {
        states[i][train[i].0] = 1.0; // labeled: one-hot
    }
    for i in train_n..n {
        for c in 0..n_classes {
            states[i][c] = 1.0 / n_classes as f64; // unlabeled: uniform
        }
    }

    let propagated = web_sweep(&adjacency, &states, sweep_depth);

    // Predict from propagated states
    let mut graph_correct = 0usize;
    for (test_idx, (true_class, _)) in test.iter().enumerate() {
        let idx = train_n + test_idx;
        let mut best_c = 0;
        let mut best_p = 0.0f64;
        for c in 0..n_classes {
            if propagated[idx][c] > best_p {
                best_p = propagated[idx][c];
                best_c = c;
            }
        }
        if best_c == *true_class { graph_correct += 1; }
    }
    let graph_acc = graph_correct as f64 / test.len() as f64;
    println!("graph face (Web.sweep, depth={sweep_depth}): {:.3}s", t0.elapsed().as_secs_f64());
    println!("  accuracy={:.4} ({}/{})", graph_acc, graph_correct, test.len());

    // Phase 4: Consensus dual-engine
    // When hashmap and graph agree -> certain (drift-free per dualEngine_drift_free)
    // When they disagree -> flagged
    let mut consensus_correct = 0usize;
    let mut consensus_certain = 0usize;
    let mut consensus_flagged = 0usize;
    let mut flagged_correct = 0usize;

    for (test_idx, (true_class, _)) in test.iter().enumerate() {
        let idx = train_n + test_idx;
        // Hashmap prediction: NN class
        let mut best_sim = -1.0f64;
        let mut hashmap_class = 0usize;
        for train_i in 0..train_n {
            let sim = cosine_sim(&feats[idx], &feats[train_i]);
            if sim > best_sim {
                best_sim = sim;
                hashmap_class = train[train_i].0;
            }
        }
        // Graph prediction
        let mut graph_class = 0usize;
        let mut best_p = 0.0f64;
        for c in 0..n_classes {
            if propagated[idx][c] > best_p {
                best_p = propagated[idx][c];
                graph_class = c;
            }
        }

        // Consensus
        if hashmap_class == graph_class {
            consensus_certain += 1;
            if hashmap_class == *true_class { consensus_correct += 1; }
        } else {
            consensus_flagged += 1;
            // Flagged: fall back to hashmap (memorize face is anchor per dualEngine_drift_free)
            if hashmap_class == *true_class { flagged_correct += 1; }
        }
    }

    let consensus_acc = consensus_correct as f64 / test.len() as f64;
    println!("\n=== Consensus dual-engine ===");
    println!("  certain={}/{}, flagged={}/{}",
        consensus_certain, test.len(), consensus_flagged, test.len());
    println!("  certain accuracy={:.4}", {
        if consensus_certain > 0 { consensus_correct as f64 / consensus_certain as f64 } else { 0.0 }
    });
    println!("  overall accuracy={:.4} ({}/{})", consensus_acc, consensus_correct, test.len());
    if consensus_flagged > 0 {
        println!("  flagged accuracy={:.4} ({flagged_correct}/{consensus_flagged})", flagged_correct as f64 / consensus_flagged as f64);
    }

    println!("\n=== TorchSight 7-class full leaderboard ===");
    println!("  Beam q4_K_M (LoRA):             95.0%");
    println!("  Web.sweep graph face (this):    {:.1}%  (no neural params, no training)", graph_acc * 100.0);
    println!("  Consensus dual-engine (this):   {:.1}%", consensus_acc * 100.0);
    println!("  Hashmap memorize (this):        {:.1}%", hashmap_acc * 100.0);
    println!("  CountLM delta:                  32.2%");
    println!("  KNN TF-IDF:                     43.4%");
    println!("  GBM trigrams:                   20.6%");
    println!("\n  Zero neural parameters. Zero training. Zero Python. Web.sweep is a fold.");
}

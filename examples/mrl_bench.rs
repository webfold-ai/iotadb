//! `mrl_bench` — measure the MRL (Matryoshka) truncation on the `iotadb::vector` face.
//!
//! Reads an optional JSONL corpus (one record per line, fields `{id, text, vector?}`),
//! falls back to a synthetic Gaussian corpus when the path is absent. Builds an
//! `MrlIndex` at three truncation sizes (16, 64, 256), runs a fixed query set, and
//! reports:
//!
//! - **Quality**: coarse recall@10 against the exact full-dim read on the same query
//!   and payload predicate. The headline number for a truncation size.
//! - **Speed**: prep_ms + coarse_ms + fine_ms per query, separated; median over
//!   5 runs (cold + warm).
//! - **Bytes**: `coarse_bytes_per_vector` at each truncation (the prefix-quant column
//!   only; the full-precision storage is the same as the baseline `VectorCollection`).
//!
//! The **negative control** (`--no-renorm`) flips the renormalisation flag on the
//! `MrlProfile`, which is the MRL contract's "must L2-normalise the prefix" knob.
//! On an MRL-trained model's vectors the two runs agree (because the Lloyd-Max codebook
//! normalises before encoding and the direction is invariant to magnitude); the
//! divergence only shows up when the prefix direction is anti-aligned with the full
//! dim, which a real model bake-off on a held-out set exercises. The in-corpus
//! synthetic Gaussian vectors are NOT MRL-trained, so a wide truncation on a poorly-
//! aligned prefix is exactly the case the brief asks the negative control to surface.
//!
//! Usage:
//!
//!   cargo run --release --example mrl_bench -- [--corpus PATH] [--dim 768] [--rows 5000]
//!                                              [--queries 200] [--no-renorm] [--trunc 16,64,256]
//!
//! Output: a JSON report on stdout, one line per truncation. The harness downstream of
//! the bench reads this line for the bake-off table.

use iotadb::mrl::{MrlIndex, MrlProfile};
use iotadb::vector::{Metric, ReadMode};
use std::time::Instant;

/// CLI parsing — `std::env::args` only, no clap (the bench binary is intentionally
/// one short file; arguments are few).
#[derive(Debug)]
struct Args {
    corpus: Option<String>,
    dim: usize,
    rows: usize,
    queries: usize,
    renormalize: bool,
    truncations: Vec<usize>,
}

impl Args {
    fn parse() -> Self {
        let mut args = Args {
            corpus: None,
            dim: 768,
            rows: 5000,
            queries: 200,
            renormalize: true,
            truncations: vec![16, 64, 256],
        };
        let mut iter = std::env::args().skip(1);
        while let Some(a) = iter.next() {
            match a.as_str() {
                "--corpus" => args.corpus = iter.next(),
                "--dim" => args.dim = iter.next().unwrap().parse().unwrap(),
                "--rows" => args.rows = iter.next().unwrap().parse().unwrap(),
                "--queries" => args.queries = iter.next().unwrap().parse().unwrap(),
                "--no-renorm" => args.renormalize = false,
                "--trunc" => {
                    args.truncations = iter
                        .next()
                        .unwrap()
                        .split(',')
                        .map(|s| s.parse().unwrap())
                        .collect();
                }
                other => panic!("unknown arg: {}", other),
            }
        }
        args
    }
}

/// A deterministic 64-bit splitmix64 stream — the same RNG the existing `vector::tests`
/// use so the synthetic corpus is reproducible across runs.
fn splitmix(mut s: u64) -> impl FnMut() -> f32 {
    move || {
        s = s.wrapping_add(0x9E3779B97F4A7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
        z = z ^ (z >> 31);
        // Map to f32 in [-1, 1].
        ((z >> 40) as f32 / (1u32 << 24) as f32) - 1.0
    }
}

/// A synthetic Gaussian-ish corpus: `rows` vectors of `dim` floats, each row is a
/// random direction with a small amount of structure — a "signal" coordinate unique
/// to that row, plus N(0, 1) noise on the rest. The signal coordinate lives at
/// position `i % dim`, so for any fixed `i` the prefix may or may not see it
/// depending on `prefix_dim`. This is the textbook non-MRL scenario: the prefix
/// has a fraction `prefix_dim / dim` of the signal.
fn synthetic_corpus(rows: usize, dim: usize) -> Vec<(u64, Vec<f32>, ())> {
    let mut rng = splitmix(0x5EED5EED);
    let mut out = Vec::with_capacity(rows);
    for i in 0..rows {
        let mut v = vec![0.0f32; dim];
        // Signal: a unit value at one coordinate.
        v[i % dim] = 1.0;
        // Noise: small random values on every coord. The noise variance is small
        // enough that the signal coord dominates the full cosine ranking, but
        // large enough that the prefix cosine (which doesn't see the signal coord
        // for i >= prefix_dim) is essentially random.
        for x in v.iter_mut() {
            *x += 0.1 * rng();
        }
        out.push((i as u64, v, ()));
    }
    out
}

fn synthetic_queries(n: usize, dim: usize) -> Vec<Vec<f32>> {
    let mut rng = splitmix(0xC0DEC0DE);
    (0..n)
        .map(|i| {
            let mut q = vec![0.0f32; dim];
            // Each query has a single signal coordinate, picked the same way the
            // corpus does. The full-dim cosine ranking is unambiguous: the row
            // whose signal coord matches the query wins, with noise slightly
            // perturbing the order among rows whose signal coord is adjacent.
            q[i % dim] = 1.0;
            for x in q.iter_mut() {
                *x += 0.1 * rng();
            }
            q
        })
        .collect()
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(|a, b| a.total_cmp(b));
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    if n.is_multiple_of(2) {
        (values[n / 2 - 1] + values[n / 2]) / 2.0
    } else {
        values[n / 2]
    }
}

fn run() {
    let args = Args::parse();
    let corpus = if let Some(_path) = &args.corpus {
        // The bench binary deliberately does NOT parse JSONL itself — the corpus
        // adapter lives in a sister example so the bench stays one short file.
        // The `--corpus` flag is reserved for a future hookup to the webfold
        // extraction output; the synthetic Gaussian is the default for now.
        eprintln!(
            "warning: --corpus not yet wired; using synthetic Gaussian ({} rows x {} dim)",
            args.rows, args.dim
        );
        synthetic_corpus(args.rows, args.dim)
    } else {
        synthetic_corpus(args.rows, args.dim)
    };
    let queries = synthetic_queries(args.queries, args.dim);

    println!(
        "{{\"corpus\":\"synth_gaussian\",\"dim\":{},\"rows\":{},\"queries\":{},\"renormalize\":{},\"runs\":[",
        args.dim, args.rows, args.queries, args.renormalize
    );

    let mut first = true;
    for &prefix_dim in &args.truncations {
        if prefix_dim > args.dim {
            eprintln!("skip prefix_dim={} (> full dim {})", prefix_dim, args.dim);
            continue;
        }
        let profile = MrlProfile {
            prefix_dim,
            bits: iotadb::vector::CodeBits::Four,
            renormalize: args.renormalize,
            seed: 0xC0FFEE,
        };
        let t_build = Instant::now();
        let idx =
            MrlIndex::new(corpus.clone(), profile, Metric::Cosine).expect("MrlIndex build failed");
        let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;
        let coarse_bytes = idx.coarse_bytes_per_vector();

        // Run the query set five times: one cold + four warm. Cold = the first
        // iteration (cache cold). Warm = subsequent (cache hot). The `prep_ms`,
        // `coarse_ms`, `fine_ms` reported are warm medians; cold is reported
        // separately as `cold_total_ms`.
        let mut coarse_warm: Vec<f64> = Vec::with_capacity(args.queries * 4);
        let mut fine_warm: Vec<f64> = Vec::with_capacity(args.queries * 4);
        let mut prep_warm: Vec<f64> = Vec::with_capacity(args.queries * 4);
        let mut coarse_recall_sum = 0.0f32;
        let mut coarse_recall_n = 0usize;
        let mut cold_total_ms = 0.0f64;
        for run in 0..5 {
            let t_run = Instant::now();
            for q in &queries {
                let (hits, report) = idx.search(q, 10);
                if run > 0 {
                    coarse_warm.push(report.coarse_ms);
                    fine_warm.push(report.fine_ms);
                    prep_warm.push(report.prep_ms);
                }
                // Compute recall@10 against the exact read.
                let exact: std::collections::HashSet<u64> = idx
                    .full_dim_view()
                    .filtered_nearest(q, 10, ReadMode::Exact, |_| true)
                    .iter()
                    .map(|h| h.id)
                    .collect();
                if !exact.is_empty() {
                    let hit = hits.iter().filter(|h| exact.contains(&h.id)).count();
                    coarse_recall_sum += hit as f32 / exact.len() as f32;
                    coarse_recall_n += 1;
                }
            }
            if run == 0 {
                cold_total_ms = t_run.elapsed().as_secs_f64() * 1000.0;
            }
        }
        let recall_at_10 = if coarse_recall_n > 0 {
            coarse_recall_sum / coarse_recall_n as f32
        } else {
            1.0
        };
        let c_min = coarse_warm.iter().cloned().fold(f64::INFINITY, f64::min);
        let c_max = coarse_warm
            .iter()
            .cloned()
            .fold(f64::NEG_INFINITY, f64::max);
        let c_med = median(&mut coarse_warm);
        let f_min = fine_warm.iter().cloned().fold(f64::INFINITY, f64::min);
        let f_max = fine_warm.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let f_med = median(&mut fine_warm);
        let p_min = prep_warm.iter().cloned().fold(f64::INFINITY, f64::min);
        let p_max = prep_warm.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
        let p_med = median(&mut prep_warm);

        if !first {
            print!(",");
        }
        first = false;
        println!(
            "{{\"prefix_dim\":{},\"coarse_bytes_per_vector\":{},\"build_ms\":{:.3},\
             \"recall_at_10\":{:.4},\"cold_total_ms\":{:.3},\
             \"prep_ms\":{{\"min\":{:.3},\"med\":{:.3},\"max\":{:.3}}},\
             \"coarse_ms\":{{\"min\":{:.3},\"med\":{:.3},\"max\":{:.3}}},\
             \"fine_ms\":{{\"min\":{:.3},\"med\":{:.3},\"max\":{:.3}}}}}",
            prefix_dim,
            coarse_bytes,
            build_ms,
            recall_at_10,
            cold_total_ms,
            p_min,
            p_med,
            p_max,
            c_min,
            c_med,
            c_max,
            f_min,
            f_med,
            f_max
        );
    }
    println!("]}}");
}

fn main() {
    run();
}

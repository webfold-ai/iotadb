//! `Codebook`/`fit`/`assign` — the δS=0 Lloyd codebook fit (Song `Boost.lean`'s `lloydFit`/
//! `cbAssign`), the piece of `modelfold::boost::quant` that `sangdb`'s checkpoint-compression face
//! (`compress_tensor` below, in `sangdb/mod.rs`) actually calls.
//!
//! Ported verbatim from `modelfold::boost::quant` (2026-08-19) so `sangdb/mod.rs` — compiled
//! unconditionally under plain `native` — stops forcing a `native`-only bedrock consumer (e.g.
//! `hosting-runtime`) to compile the rest of `modelfold` for these two free functions.
//!
//! **Deliberately partial**, unlike the `switchyard`/`guard` port: `modelfold::boost::quant` also
//! has `quantize`, `QLeafStat`, `quantized_histogram`, and `dense_dequant` — the mixed-precision
//! gradient-boosting histogram machinery `Codebook`/`fit`/`assign` were themselves written for
//! (see that module's own doc comment). Those four are unused here (`sangdb` calls only `fit` and
//! `assign`, and reads only `Codebook.levels` — never `.codes`/`.scale`, never the boosting
//! histogram at all) and were left behind in `modelfold`: porting them would mean also porting
//! `hashtrinity::{Monoid, Regen, Table}` accumulation code and `crate::boost::LeafStat` for zero
//! callers on this side. If `sangdb` ever needs the histogram path too, port it then, not now.
//!
//! Not part of `sangdb`'s persisted format: `compress_tensor` (in `sangdb/mod.rs`) reads
//! `cb.levels` out of the `Codebook` this `fit` returns and copies it into bedrock's own
//! `CompressedTensor { shape, levels, indices }`, which has its own hand-rolled
//! length-prefixed `serialize`/checkout format — the `Codebook` struct itself is never
//! serialized, so this port carries no on-disk-compatibility risk.

/// A δS=0 Lloyd codebook: `K` data-fit levels, their signed integer codes on the `[-nmax, nmax]`
/// grid, and the dequant scale (`real ≈ code · scale`). The codebook is the whole freedom; `K`
/// picks the precision.
#[derive(Clone, Debug, PartialEq)]
pub struct Codebook {
    /// The `K` centroids (data-fit levels), each an `x = B/U` (cluster mean).
    pub levels: Vec<f64>,
    /// Each level's signed int code on the `[-nmax, nmax]` grid (`round(level / scale)`).
    pub codes: Vec<i32>,
    /// The dequant scale: `real ≈ code · scale`. Zero for an all-zero column.
    pub scale: f64,
}

/// Nearest centroid — the NB select (Song `cbAssign`): index of the closest level to `x`.
/// Public so a caller can use the codebook's LEVEL INDEX itself as a coordinate (e.g. a joint
/// multi-feature hashmap key), not just the dequant code `quantize` rides — the same `cbAssign`,
/// exposed at its natural return type instead of re-derived from `quantize`'s int-grid encoding.
#[inline]
#[must_use]
pub fn assign(x: f64, levels: &[f64]) -> usize {
    let mut bj = 0usize;
    let mut bd = f64::INFINITY;
    for (j, &c) in levels.iter().enumerate() {
        let d = (x - c).abs();
        if d < bd {
            bd = d;
            bj = j;
        }
    }
    bj
}

/// **Fit a `K`-level δS=0 codebook** to `xs` (Song `lloydFit`). Quantile-init on a strided sample
/// (concentrated-gradient-safe, unlike a uniform grid), then iterate the Lloyd step:
/// SELECT nearest (NB) → ACCUMULATE per cluster (B/U) → centroid = `x = B/U` (cluster sum / count),
/// to the fixed point. `nmax` scales the final levels onto the signed integer grid (127 int8,
/// 7 int4, 1 ternary).
#[must_use]
pub fn fit(xs: &[f64], k: usize, iters: usize, nmax: i32) -> Codebook {
    assert!(k >= 1 && !xs.is_empty());
    // strided sample (Song fits on 65536 points; the codebook is a distribution summary)
    let ns = xs.len().min(65_536);
    let stride = (xs.len() / ns).max(1);
    let mut sample: Vec<f64> = (0..ns)
        .map(|i| xs[(i * stride).min(xs.len() - 1)])
        .collect();
    sample.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let m = sample.len();
    // quantile init: the (i+0.5)/K order statistic (levels where the mass is)
    let mut levels: Vec<f64> = (0..k)
        .map(|i| {
            let idx = (((i as f64 + 0.5) / k as f64) * m as f64) as usize;
            sample[idx.min(m - 1)]
        })
        .collect();
    for _ in 0..iters {
        let mut sum = vec![0.0f64; k];
        let mut cnt = vec![0u64; k];
        for &x in &sample {
            let j = assign(x, &levels);
            sum[j] += x; // ACCUMULATE (the B/U numerator/denominator)
            cnt[j] += 1;
        }
        for j in 0..k {
            if cnt[j] > 0 {
                levels[j] = sum[j] / cnt[j] as f64; // centroid = x = B/U
            }
        }
    }
    let absmax = levels.iter().fold(0.0f64, |mx, &v| mx.max(v.abs()));
    let scale = if absmax > 0.0 {
        absmax / f64::from(nmax)
    } else {
        0.0
    };
    let inv = if scale > 0.0 { 1.0 / scale } else { 0.0 };
    let codes: Vec<i32> = levels.iter().map(|&v| (v * inv).round() as i32).collect();
    Codebook {
        levels,
        codes,
        scale,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The ternary (K=3) fit recovers the three modes {−, 0, +} where the mass is (data-fit) —
    /// same fixture as `modelfold::boost::quant`'s own test, kept here so this port's behavior is
    /// checked directly rather than assumed identical from reading the source.
    #[test]
    fn ternary_codebook_recovers_modes() {
        let xs = vec![-1.0, -1.0, 0.0, 0.0, 0.0, 1.0, 1.0];
        let cb = fit(&xs, 3, 12, 1);
        assert!(cb.levels[0] < -0.5, "left mode: {:?}", cb.levels);
        assert!(cb.levels[1].abs() < 0.01, "zero mode: {:?}", cb.levels);
        assert!(cb.levels[2] > 0.5, "right mode: {:?}", cb.levels);
        assert_eq!(cb.codes, vec![-1, 0, 1], "ternary int codes");
    }
}

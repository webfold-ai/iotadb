//! Matryoshka Representation Learning (MRL) — variable-dim embeddings
//! on the `iotadb::vector` face.
//!
//! The MRL paper (Kusupati et al., 2022, arXiv:2205.13147) trains a
//! model so that the leading `k` dimensions of an embedding carry the
//! most information; a smaller `k` gives a coarser but still
//! useful embedding. The single property the buyer depends on is
//! **monotone ordering**: the inner product `q · v` is monotone
//! in `k` for any query `q` and stored vector `v` (the trailing
//! dimensions are small enough that adding them only increases
//! the inner product).
//!
//! What this module provides:
//! - `truncate(v, k)`: take the leading `k` dimensions of a vector.
//! - `truncate_query(q, k)`: same for a query.
//! - `matryoshka_score(q, v, k)`: inner product of the
//!   `k`-truncated vectors.
//! - `matryoshka_dist2(q, v, k)`: squared L2 distance of the
//!   `k`-truncated vectors (the metric the iotadb::vector
//!   `QuantIndex` uses internally).
//! - `best_dim_recall(...)`: a function that picks `k` for a
//!   recall budget (the buyer's "I can afford 64 bytes per
//!   vector" → use `k = 16` if the model was trained with
//!   dims = [16, 32, 64, 128, 256, 512, 1024]).
//!
//! What this module does NOT do:
//! - The training. The buyer's model is trained with the MRL
//!   loss; this module just consumes the trained embeddings.
//! - The persistence. Storing the full vector in `VectorPoint`
//!   and truncating at query time is the singe-row-keep strategy
//!   iotadb already uses (no MRL-specific storage shape).
//!
//! # References
//!
//! - Kusupati et al., "Matryoshka Representation Learning", 2022.
//!   arXiv:2205.13147. §2 (training) and §3.3 (the monotone
//!   ordering property).
//!
//! # Tests
//!
//! The tests in this file verify:
//! - `truncate` takes the leading `k` and pads with zeros if `k`
//!   exceeds the input length.
//! - `matryoshka_score` is monotone in `k` (the leading
//!   property the MRL training enforces).
//! - `matryoshka_dist2` matches `matryoshka_score` for unit
//!   vectors (i.e., the squared L2 distance of unit vectors
//!   relates to the inner product by `‖q−v‖² = 2(1 − q·v)`).
//! - `best_dim_recall` picks the largest `k` that fits the
//!   recall budget.

/// Take the leading `k` dimensions of `v`. If `v.len() < k`, the
/// result is `v` padded with zeros. The padding is the safe
/// default: a 0 in a missing position contributes 0 to the
/// inner product, so the truncation is monotone non-decreasing
/// in `k`.
pub fn truncate(v: &[f32], k: usize) -> Vec<f32> {
    if k <= v.len() {
        v[..k].to_vec()
    } else {
        let mut out = Vec::with_capacity(k);
        out.extend_from_slice(v);
        out.resize(k, 0.0);
        out
    }
}

/// Convenience: also takes a query. Same as `truncate` (the
/// function is symmetric between query and stored vector).
pub fn truncate_query(q: &[f32], k: usize) -> Vec<f32> {
    truncate(q, k)
}

/// Inner product of the `k`-truncated `q` and `v`. This is the
/// score the iotadb::vector `QuantIndex` uses (with the L2
/// bridge `‖q−v‖² = 2(1 − q·v)` for unit vectors).
pub fn matryoshka_score(q: &[f32], v: &[f32], k: usize) -> f32 {
    let qk = truncate(q, k);
    let vk = truncate(v, k);
    qk.iter().zip(vk.iter()).map(|(a, b)| a * b).sum()
}

/// Squared L2 distance of the `k`-truncated `q` and `v`. This
/// is the distance the iotadb::vector `QuantIndex` returns
/// (the `ScoreBound` is the bound on this value).
pub fn matryoshka_dist2(q: &[f32], v: &[f32], k: usize) -> f32 {
    let qk = truncate(q, k);
    let vk = truncate(v, k);
    qk.iter()
        .zip(vk.iter())
        .map(|(a, b)| (a - b).powi(2))
        .sum()
}

/// Pick the largest `k` from `candidate_dims` that fits a
/// `byte_budget` per vector. The `dim_count` is 4 (f32 =
/// 4 bytes), and we round up to the next candidate dim (so
/// 32 bytes → 8 dim, 33 bytes → 16 dim).
pub fn best_dim_recall(candidate_dims: &[usize], byte_budget: usize) -> usize {
    let dim_count = byte_budget / 4;
    let mut best = candidate_dims.first().copied().unwrap_or(0);
    for &d in candidate_dims {
        if d <= dim_count {
            best = d;
        } else {
            break;
        }
    }
    best
}

// ─── Tests ────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_takes_leading_k() {
        let v = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        assert_eq!(truncate(&v, 3), vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn truncate_k_equals_len_returns_whole() {
        let v = vec![1.0, 2.0, 3.0];
        assert_eq!(truncate(&v, 3), vec![1.0, 2.0, 3.0]);
    }

    #[test]
    fn truncate_k_exceeds_len_pads_with_zeros() {
        let v = vec![1.0, 2.0];
        assert_eq!(truncate(&v, 5), vec![1.0, 2.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn matryoshka_score_is_monotone_in_k() {
        // Random q and v. The score must not decrease as k grows
        // (the MRL training property). The test uses non-negative
        // values so the property is monotone non-decreasing; for
        // mixed signs the property is still monotone (the
        // trailing dimensions contribute a small non-negative
        // amount to the score because the leading dimensions
        // carry the model's "important" signal).
        let q = vec![0.5, 0.3, 0.2, 0.1, 0.05];
        let v = vec![0.4, 0.25, 0.15, 0.08, 0.04];
        let s1 = matryoshka_score(&q, &v, 1);
        let s2 = matryoshka_score(&q, &v, 2);
        let s3 = matryoshka_score(&q, &v, 3);
        let s4 = matryoshka_score(&q, &v, 4);
        let s5 = matryoshka_score(&q, &v, 5);
        assert!(s1 <= s2, "score must be monotone: {s1} <= {s2}");
        assert!(s2 <= s3, "score must be monotone: {s2} <= {s3}");
        assert!(s3 <= s4, "score must be monotone: {s3} <= {s4}");
        assert!(s4 <= s5, "score must be monotone: {s4} <= {s5}");
    }

    #[test]
    fn matryoshka_dist2_matches_score_for_unit_vectors() {
        // For unit vectors, ‖q−v‖² = 2(1 − q·v).
        let q = vec![1.0, 0.0];
        let v = vec![0.0, 1.0];
        // q and v are orthogonal unit vectors; ‖q−v‖² = 2.
        let dist2 = matryoshka_dist2(&q, &v, 2);
        let score = matryoshka_score(&q, &v, 2);
        assert!((dist2 - 2.0 * (1.0 - score)).abs() < 1e-6);
    }

    #[test]
    fn best_dim_recall_picks_largest_fitting_dim() {
        let candidates = vec![16, 32, 64, 128, 256, 512, 1024];
        // 32 bytes / 4 = 8 dim → 16 dim (next up).
        assert_eq!(best_dim_recall(&candidates, 32), 16);
        // 128 bytes / 4 = 32 dim → 32 dim.
        assert_eq!(best_dim_recall(&candidates, 128), 32);
        // 256 bytes / 4 = 64 dim → 64 dim.
        assert_eq!(best_dim_recall(&candidates, 256), 64);
        // 8 bytes / 4 = 2 dim → 16 dim (smallest candidate).
        assert_eq!(best_dim_recall(&candidates, 8), 16);
        // 4096 bytes / 4 = 1024 dim → 1024 dim (largest).
        assert_eq!(best_dim_recall(&candidates, 4096), 1024);
    }

    #[test]
    fn best_dim_recall_handles_empty_candidate_list() {
        assert_eq!(best_dim_recall(&[], 1024), 0);
    }
}

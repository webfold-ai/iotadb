//! Calibrated abstention for memory recall (E2 of the 15 Dec take-ins; Orca item 577).
//!
//! `memory_recall` ranks the store and returns hits. A ranking always returns
//! something, so a question the store cannot answer still gets a confident-looking
//! list. The abstention is the missing decision: when the best fused score is below
//! a calibrated threshold the honest reply is "nothing here answers this".
//!
//! The threshold is not a guess. It is the quantile of the UNKNOWN-query top-score
//! distribution that fixes the abstain precision at the pre-registered target
//! ([`TARGET_ABSTAIN_PRECISION`]), read once off the committed benchmark fixture
//! (`tests/fixtures/memory-abstain-577/`, seed [`CALIBRATION_SEED`]). The interval
//! is a statfold 95 percent interval: the mean ± 1.96 SEM of the exact moments
//! ([`mean_interval95`]) for the two rates, and the distribution-free order-statistic
//! interval ([`quantile_interval95`]) for the threshold itself.
//!
//! The default in [`CALIBRATED_ABSTAIN_THRESHOLD`] is that calibrated value. A
//! caller keeps the pre-abstention behaviour by constructing the server with
//! `None` (`Server::with_abstain_threshold`), which is what the old code did.

use crate::memory::FusionModel;
use crate::memory::MemoryStore;
use statfold::Moments;

/// Seed the benchmark fixture was drawn with. The fixture is committed, so a
/// re-run reads the same file; the seed is recorded so the draw is auditable.
pub const CALIBRATION_SEED: u64 = 577;

/// The pre-registered abstain precision (the share of unknown queries that must
/// abstain for the threshold to count as calibrated).
pub const TARGET_ABSTAIN_PRECISION: f64 = 0.95;

/// The pre-registered allowed loss in known-query recall@5, in absolute points.
pub const KNOWN_RECALL_TOLERANCE: f64 = 0.01;

/// The calibrated abstain threshold: the 95th percentile of the unknown-query top
/// scores in the committed fixture. Its 95 percent interval is
/// [`CALIBRATION_INTERVAL_95`]. Scores at or above it are answered.
pub const CALIBRATED_ABSTAIN_THRESHOLD: f32 = 0.004263434;

/// The 95 percent interval of [`CALIBRATED_ABSTAIN_THRESHOLD`] from the fixture's
/// order statistics (distribution-free, exact binomial coverage).
pub const CALIBRATION_INTERVAL_95: (f64, f64) = (0.004263433627784252, 0.004263433627784252);

/// The top fused score of one recall: the number the abstain compares.
#[must_use]
pub fn top_score(
    store: &MemoryStore,
    ctx: &crate::memory::access::QueryContext<'_>,
    query: &str,
    query_session: usize,
    limit: usize,
    fusion: &FusionModel,
) -> Option<f32> {
    store
        .search(ctx, query, query_session, limit, fusion)
        .first()
        .map(|hit| hit.score)
}

/// Whether one recall abstains: only when a threshold is configured AND the
/// best score is below it. An empty result abstains under any threshold.
#[must_use]
pub fn abstains(top: Option<f32>, threshold: Option<f32>) -> bool {
    match (top, threshold) {
        (Some(_), None) => false,
        (Some(top), Some(threshold)) => top < threshold,
        (None, Some(_)) => true,
        (None, None) => false,
    }
}

/// The threshold that fixes the abstain precision on `unknown` scores at
/// `target`: the next representable score above the `(allowed + 1)`-th largest
/// unknown score, `allowed = floor((1 - target) * n)`. At most `allowed` unknown
/// queries are strictly above it (ties at the anchor abstain too), so at least
/// `target` of them abstain. `None` when the set is empty or the target is out of
/// range.
#[must_use]
pub fn threshold_for_precision(unknown: &[f32], target: f64) -> Option<f32> {
    if unknown.is_empty() || !(0.0..=1.0).contains(&target) {
        return None;
    }
    let n = unknown.len();
    let allowed = (((1.0 - target) * n as f64).floor() as usize).min(n - 1);
    let mut sorted = unknown.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    Some(next_score_above(sorted[n - allowed - 1]))
}

/// The next representable `f32` strictly above `v` (scores are non-negative).
fn next_score_above(v: f32) -> f32 {
    if v < 0.0 {
        f32::from_bits(v.to_bits() - 1)
    } else {
        f32::from_bits(v.to_bits() + 1)
    }
}

/// The 95 percent interval of the mean of `xs` from statfold's exact moments:
/// `mean ± 1.96 * SEM`. This is the interval quoted for the two measured rates.
#[must_use]
pub fn mean_interval95(xs: &[f64]) -> Option<(f64, f64)> {
    let moments = Moments::from_slice(xs);
    let mean = moments.mean()?;
    let half = 1.96 * moments.sem()?;
    Some((mean - half, mean + half))
}

/// The distribution-free 95 percent interval of the `p` quantile of `scores`,
/// from its order statistics: the narrowest `[X_(j), X_(k)]` whose exact
/// binomial coverage `P(j <= B <= k - 1)`, `B ~ Binomial(n, p)`, is at least 95
/// percent. No distributional assumption is made.
#[must_use]
pub fn quantile_interval95(scores: &[f32], p: f64) -> Option<(f32, f32)> {
    let n = scores.len();
    if n == 0 || !(0.0..=1.0).contains(&p) {
        return None;
    }
    let mut sorted = scores.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    // Binomial pmf once; the range probabilities are prefix sums.
    let mut pmf = vec![0.0f64; n + 1];
    let mut log_fact = vec![0.0f64; n + 1];
    for i in 1..=n {
        log_fact[i] = log_fact[i - 1] + (i as f64).ln();
    }
    for (b, slot) in pmf.iter_mut().enumerate() {
        let ln = log_fact[n] - log_fact[b] - log_fact[n - b]
            + b as f64 * p.ln()
            + (n - b) as f64 * (1.0 - p).ln();
        *slot = ln.exp();
    }
    let mut best: Option<(usize, usize)> = None;
    for j in 0..n {
        let mut coverage = 0.0;
        for k in (j + 1)..=n {
            coverage += pmf[k - 1];
            if coverage >= TARGET_ABSTAIN_PRECISION
                && best.is_none_or(|(bj, bk)| (k - j) < (bk - bj))
            {
                best = Some((j, k));
            }
        }
    }
    let (j, k) = best?;
    Some((sorted[j], sorted[k - 1]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_threshold_leaves_at_most_the_allowed_share_above_it() {
        let scores: Vec<f32> = (0..200).map(|i| i as f32 / 100.0).collect();
        let threshold = threshold_for_precision(&scores, TARGET_ABSTAIN_PRECISION).unwrap();
        let above = scores.iter().filter(|score| **score >= threshold).count();
        assert!(above <= 10, "{above} above {threshold}");
        assert!(threshold > 1.89 && threshold < 1.9, "{threshold}");
    }

    #[test]
    fn tied_scores_abstain_together() {
        // Every unknown ties at the maximum: a threshold at it would answer all
        // 200, so the calibration moves strictly above the tie.
        let scores = vec![1.0f32; 200];
        let threshold = threshold_for_precision(&scores, TARGET_ABSTAIN_PRECISION).unwrap();
        assert!(threshold > 1.0);
        assert!(scores.iter().all(|score| *score < threshold));
        assert_eq!(threshold_for_precision(&[], TARGET_ABSTAIN_PRECISION), None);
    }

    #[test]
    fn the_abstain_decision_table() {
        assert!(!abstains(Some(2.0), None), "no threshold, no abstain");
        assert!(
            !abstains(Some(2.0), Some(2.0)),
            "at the threshold is answered"
        );
        assert!(
            abstains(Some(1.99), Some(2.0)),
            "below the threshold abstains"
        );
        assert!(abstains(None, Some(2.0)), "an empty ranking abstains");
        assert!(!abstains(None, None));
    }

    #[test]
    fn the_mean_interval_is_the_exact_moments() {
        let xs: Vec<f64> = (0..200).map(|i| f64::from(u8::from(i < 190))).collect();
        let (low, high) = mean_interval95(&xs).unwrap();
        // statfold's moments carry the SAMPLE variance (n - 1 denominator), so the
        // half-width is 1.96 * sqrt(s^2 / n).
        let mean = xs.iter().sum::<f64>() / xs.len() as f64;
        let variance = xs.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / (xs.len() - 1) as f64;
        let half = 1.96 * (variance / xs.len() as f64).sqrt();
        assert!(
            (low - (mean - half)).abs() < 1e-12,
            "{low} vs {}",
            mean - half
        );
        assert!(
            (high - (mean + half)).abs() < 1e-12,
            "{high} vs {}",
            mean + half
        );
        assert_eq!(mean_interval95(&[1.0, 1.0]), Some((1.0, 1.0)));
    }

    #[test]
    fn the_quantile_interval_covers_the_quantile() {
        let scores: Vec<f32> = (0..200).map(|i| i as f32).collect();
        let (low, high) = quantile_interval95(&scores, 0.95).unwrap();
        assert!(low <= 190.0 && 190.0 <= high, "[{low}, {high}]");
        assert_eq!(quantile_interval95(&[], 0.95), None);
    }
}

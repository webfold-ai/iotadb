//! Stability between two validation sets: population stability per source, and the ranking's.
//!
//! ## The two reads, written down before they were implemented
//!
//! A **validation set** is a list of scored rows: each row names its source, carries a numeric
//! score and a binary label (the thing the score is meant to rank).
//!
//! **Population stability index (PSI)** compares one source's score distribution in a reference
//! set with the same source's in a current set. The bins are the reference's quantiles (ten by
//! default): the reference is sorted and an edge cut at `q/bins` for every `q` in `1..bins`. With
//! `e_i` and `a_i` the shares of the reference and current rows in bin `i`,
//!
//! ```text
//! PSI = Σ_i (a_i − e_i) · ln(a_i / e_i)
//! ```
//!
//! and every share is floored at [`PSI_EPSILON`] first, so an empty bin is finite rather than
//! infinite. PSI is zero for identical distributions and grows with the mass that moved. The
//! **pre-registered threshold is [`PSI_THRESHOLD`] = 0.25**: below 0.1 is noise, 0.1–0.25 is a
//! mild shift, and above 0.25 the distribution has materially moved.
//!
//! A reference set with **no spread** (every value identical) has no quantile edges to cut at -
//! every edge is that one value - so no bin comparison is defined, and a current set shifted
//! above it lands in the same last bin and reads `0.0`, "no shift", which is false. PSI reads
//! [`PSI_CONSTANT_REFERENCE_CAP`] there instead, for an identical current set as much as a
//! shifted one: identity is the set digests' answer, not PSI's. The cap is above every threshold,
//! so such a source is reported as shifted rather than silently stable.
//!
//! **Rank-ordered AUC** is the area under the ROC curve of the label ranked by the score, which
//! is the Mann–Whitney statistic with ties averaged: sort by score, give tied scores the mean of
//! the positions they cover, and for `n1` positives and `n0` negatives
//!
//! ```text
//! AUC = (Σ_{positive rows} rank − n1 (n1 + 1) / 2) / (n1 · n0)
//! ```
//!
//! `0.5` is a coin and `1` is every positive ranked above every negative. It is `None` when a set
//! has only one class, because then it measures nothing.
//!
//! The **rank-AUC delta** is `current − reference`: positive when the current set ranks its
//! positives higher, negative when lower. A ranking is called moved when `|delta|` exceeds the
//! pre-registered [`RANK_AUC_DELTA_THRESHOLD`] = 0.01.
//!
//! A source that has rows on one side only is named in [`StabilityReport::one_sided`] and never
//! scored: PSI and AUC both need two sides.

use std::collections::BTreeMap;

use super::{Outcome, Severity, ValidationRun};
use crate::experiment::schema::sha256_hex;

/// The pre-registered PSI threshold: a source has shifted when its PSI is greater.
pub const PSI_THRESHOLD: f64 = 0.25;
/// The number of reference-quantile bins PSI uses.
pub const PSI_BINS: usize = 10;
/// The floor every bin share gets before the logarithm.
pub const PSI_EPSILON: f64 = 1e-6;
/// The PSI reported when the reference set has no spread: a point mass has no quantile edges to
/// compare against, so the read is the cap `+∞` (above every threshold) rather than a number
/// that would read as "no shift".
pub const PSI_CONSTANT_REFERENCE_CAP: f64 = f64::INFINITY;
/// The pre-registered rank-AUC delta: a ranking has moved when `|delta|` is greater.
pub const RANK_AUC_DELTA_THRESHOLD: f64 = 0.01;

/// One scored row of a validation set: the source it came from, its score, and its label.
#[derive(Clone, Debug, PartialEq)]
pub struct ScoredRow {
    /// The data source the row belongs to.
    pub source: String,
    /// The model's score for the row.
    pub score: f64,
    /// Whether the row is a positive.
    pub label: bool,
}

impl ScoredRow {
    /// A scored row.
    #[must_use]
    pub fn new(source: impl Into<String>, score: f64, label: bool) -> Self {
        ScoredRow {
            source: source.into(),
            score,
            label,
        }
    }

    fn key(&self) -> String {
        format!(
            "{}\t{:016x}\t{}",
            self.source,
            self.score.to_bits(),
            u8::from(self.label)
        )
    }
}

/// The digest of a validation set: its rows' canonical keys, sorted and hashed.
///
/// The order of the rows is not part of the identity, and a score's bit pattern is, so two sets
/// that differ in one value or one label have different digests.
#[must_use]
pub fn set_digest(rows: &[ScoredRow]) -> String {
    let mut keys: Vec<String> = rows.iter().map(ScoredRow::key).collect();
    keys.sort_unstable();
    sha256_hex(keys.join("\n").as_bytes())
}

/// The population stability index of `current` against `reference` at [`PSI_BINS`] bins.
///
/// `None` when either side is empty or has no finite value to bin, and
/// [`PSI_CONSTANT_REFERENCE_CAP`] when the reference has no spread (one distinct value).
#[must_use]
pub fn psi(reference: &[f64], current: &[f64]) -> Option<f64> {
    psi_with_bins(reference, current, PSI_BINS)
}

/// The population stability index at an explicit bin count.
///
/// # Panics
/// Never: `bins == 0` returns `None`.
#[must_use]
pub fn psi_with_bins(reference: &[f64], current: &[f64], bins: usize) -> Option<f64> {
    let reference = finite(reference);
    let current = finite(current);
    if reference.is_empty() || current.is_empty() || bins == 0 {
        return None;
    }
    let mut sorted = reference.clone();
    sorted.sort_by(f64::total_cmp);
    // A reference with one distinct value is a point mass: every quantile edge is that value, so
    // the bins cannot separate a shifted current set from the reference and the formula would
    // answer 0.0 for a real shift. Report the documented cap instead of a false "no shift".
    if sorted[0] == sorted[sorted.len() - 1] {
        return Some(PSI_CONSTANT_REFERENCE_CAP);
    }
    let edges: Vec<f64> = (1..bins)
        .map(|q| quantile_sorted(&sorted, q as f64 / bins as f64))
        .collect();
    let shares = |xs: &[f64]| -> Vec<f64> {
        let mut counts = vec![0usize; bins];
        for &x in xs {
            let b = edges.partition_point(|edge| *edge <= x).min(bins - 1);
            counts[b] += 1;
        }
        counts
            .into_iter()
            .map(|c| c as f64 / xs.len() as f64)
            .collect()
    };
    let expected = shares(&reference);
    let actual = shares(&current);
    let mut psi = 0.0;
    for (e, a) in expected.iter().zip(&actual) {
        let e = e.max(PSI_EPSILON);
        let a = a.max(PSI_EPSILON);
        psi += (a - e) * (a / e).ln();
    }
    Some(psi)
}

/// The rank-ordered AUC of `labels` ordered by `scores`: the Mann–Whitney area, ties averaged.
///
/// `None` when the slices differ in length or either class is absent.
#[must_use]
pub fn rank_auc(scores: &[f64], labels: &[bool]) -> Option<f64> {
    if scores.len() != labels.len() {
        return None;
    }
    let n = scores.len();
    let n1 = labels.iter().filter(|&&l| l).count() as f64;
    let n0 = n as f64 - n1;
    if n1 == 0.0 || n0 == 0.0 {
        return None;
    }
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&i, &j| scores[i].total_cmp(&scores[j]));
    let mut ranks = vec![0.0; n];
    let mut i = 0;
    while i < n {
        let mut j = i + 1;
        while j < n && scores[order[j]].total_cmp(&scores[order[i]]) == std::cmp::Ordering::Equal {
            j += 1;
        }
        // Positions i+1 ..= j share their mean rank.
        let mean = ((i + 1) as f64 + j as f64) / 2.0;
        for k in i..j {
            ranks[order[k]] = mean;
        }
        i = j;
    }
    let positive_ranks: f64 = ranks
        .iter()
        .zip(labels)
        .filter(|(_, &l)| l)
        .map(|(r, _)| *r)
        .sum();
    Some((positive_ranks - n1 * (n1 + 1.0) / 2.0) / (n1 * n0))
}

/// One source's stability read.
#[derive(Clone, Debug, PartialEq)]
pub struct SourceStability {
    /// The source's name.
    pub source: String,
    /// Rows in the reference set.
    pub reference_rows: usize,
    /// Rows in the current set.
    pub current_rows: usize,
    /// The PSI of the current scores against the reference, when both sides have rows.
    pub psi: Option<f64>,
    /// The reference set's rank-ordered AUC, when it has both classes.
    pub reference_auc: Option<f64>,
    /// The current set's rank-ordered AUC.
    pub current_auc: Option<f64>,
    /// `current − reference`, when both AUCs exist.
    pub rank_auc_delta: Option<f64>,
}

impl SourceStability {
    /// Whether the score distribution shifted by `threshold`.
    #[must_use]
    pub fn shifted(&self, threshold: f64) -> bool {
        self.psi.is_some_and(|p| p > threshold)
    }

    /// Whether the ranking moved by [`RANK_AUC_DELTA_THRESHOLD`].
    #[must_use]
    pub fn ranking_moved(&self) -> bool {
        self.rank_auc_delta
            .is_some_and(|d| d.abs() > RANK_AUC_DELTA_THRESHOLD)
    }
}

/// The verdict for a pair of validation sets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StabilityVerdict {
    /// No source shifted, no ranking moved, no source is one-sided.
    Stable,
    /// At least one source did.
    Shift,
}

/// The stability read of one validation set against another.
#[derive(Clone, Debug, PartialEq)]
pub struct StabilityReport {
    /// The digest of the reference set.
    pub reference_digest: String,
    /// The digest of the current set.
    pub current_digest: String,
    /// The PSI threshold the report was taken at.
    pub psi_threshold: f64,
    /// One entry per source with rows on both sides, sorted by source name.
    pub sources: Vec<SourceStability>,
    /// Sources with rows on one side only, sorted.
    pub one_sided: Vec<String>,
}

impl StabilityReport {
    /// The verdict at the pre-registered thresholds.
    #[must_use]
    pub fn verdict(&self) -> StabilityVerdict {
        let shifted = self
            .sources
            .iter()
            .any(|s| s.shifted(self.psi_threshold) || s.ranking_moved());
        if shifted || !self.one_sided.is_empty() {
            StabilityVerdict::Shift
        } else {
            StabilityVerdict::Stable
        }
    }

    /// The largest measured PSI (0 when nothing was measured).
    #[must_use]
    pub fn max_psi(&self) -> f64 {
        self.sources
            .iter()
            .filter_map(|s| s.psi)
            .fold(0.0, f64::max)
    }

    /// The report as a validation run: `dataset_digest` is the CURRENT set's digest,
    /// `config_digest` is the digest of the thresholds it was read at.
    #[must_use]
    pub fn to_run(&self, target: &str, started_at: u64) -> ValidationRun {
        let config_digest = sha256_hex(
            format!(
                "stability: psi threshold {}; rank-auc delta threshold {}",
                self.psi_threshold, RANK_AUC_DELTA_THRESHOLD
            )
            .as_bytes(),
        );
        let mut outcomes = Vec::with_capacity(2 * self.sources.len() + self.one_sided.len() + 1);
        for source in &self.sources {
            let (passed, measured, detail) = match source.psi {
                Some(p) => (
                    p <= self.psi_threshold,
                    p,
                    format!(
                        "PSI {p:.4} at threshold {:.4} over {} reference and {} current rows",
                        self.psi_threshold, source.reference_rows, source.current_rows
                    ),
                ),
                None => (true, f64::NAN, "no PSI: an empty side".to_string()),
            };
            outcomes.push(Outcome {
                expectation: format!("stability:{}.psi", source.source),
                target: format!("source:{target}.{}", source.source),
                expr: "population_stability".to_string(),
                severity: Severity::Warn,
                passed,
                measured,
                unit: "psi".to_string(),
                detail,
            });
            let (passed, measured, detail) = match source.rank_auc_delta {
                Some(d) => (
                    d.abs() <= RANK_AUC_DELTA_THRESHOLD,
                    d,
                    format!(
                        "rank AUC {:.4} -> {:.4} (delta {d:+.4}, threshold ±{RANK_AUC_DELTA_THRESHOLD})",
                        source.reference_auc.unwrap_or(f64::NAN),
                        source.current_auc.unwrap_or(f64::NAN)
                    ),
                ),
                None => (
                    true,
                    f64::NAN,
                    "no rank AUC: a set with one class".to_string(),
                ),
            };
            outcomes.push(Outcome {
                expectation: format!("stability:{}.rank_auc_delta", source.source),
                target: format!("source:{target}.{}", source.source),
                expr: "rank_ordered_auc".to_string(),
                severity: Severity::Warn,
                passed,
                measured,
                unit: "auc".to_string(),
                detail,
            });
        }
        for source in &self.one_sided {
            outcomes.push(Outcome {
                expectation: format!("stability:{source}.one_sided"),
                target: format!("source:{target}.{source}"),
                expr: "source_present".to_string(),
                severity: Severity::Warn,
                passed: false,
                measured: f64::NAN,
                unit: "rows".to_string(),
                detail: "the source has rows in one set only, so nothing can be compared"
                    .to_string(),
            });
        }
        outcomes.push(Outcome {
            expectation: format!("table:{target}.stable"),
            target: format!("table:{target}"),
            expr: "stability".to_string(),
            severity: Severity::Fail,
            passed: self.verdict() == StabilityVerdict::Stable,
            measured: self.max_psi(),
            unit: "psi".to_string(),
            detail: format!(
                "{} sources compared, {} one-sided, max PSI {:.4} at threshold {:.4}",
                self.sources.len(),
                self.one_sided.len(),
                self.max_psi(),
                self.psi_threshold
            ),
        });
        ValidationRun {
            target: target.to_string(),
            suite_name: "stability".to_string(),
            config_digest,
            dataset_digest: self.current_digest.clone(),
            started_at,
            finished_at: started_at,
            outcomes,
            type_anomalies: Vec::new(),
        }
    }
}

/// Compare two validation sets at the pre-registered PSI threshold.
#[must_use]
pub fn compare(reference: &[ScoredRow], current: &[ScoredRow]) -> StabilityReport {
    compare_with_threshold(reference, current, PSI_THRESHOLD)
}

/// Compare two validation sets at an explicit PSI threshold.
#[must_use]
pub fn compare_with_threshold(
    reference: &[ScoredRow],
    current: &[ScoredRow],
    psi_threshold: f64,
) -> StabilityReport {
    let r = group_by_source(reference);
    let c = group_by_source(current);
    let mut names: Vec<&String> = r.keys().chain(c.keys()).collect();
    names.sort_unstable();
    names.dedup();
    let mut sources = Vec::new();
    let mut one_sided = Vec::new();
    for name in names {
        match (r.get(name), c.get(name)) {
            (Some(rs), Some(cs)) => {
                let (r_scores, r_labels): (Vec<f64>, Vec<bool>) =
                    rs.iter().map(|x| (x.score, x.label)).unzip();
                let (c_scores, c_labels): (Vec<f64>, Vec<bool>) =
                    cs.iter().map(|x| (x.score, x.label)).unzip();
                let reference_auc = rank_auc(&r_scores, &r_labels);
                let current_auc = rank_auc(&c_scores, &c_labels);
                sources.push(SourceStability {
                    source: name.clone(),
                    reference_rows: rs.len(),
                    current_rows: cs.len(),
                    psi: psi(&r_scores, &c_scores),
                    reference_auc,
                    current_auc,
                    rank_auc_delta: reference_auc.zip(current_auc).map(|(a, b)| b - a),
                });
            }
            _ => one_sided.push(name.clone()),
        }
    }
    StabilityReport {
        reference_digest: set_digest(reference),
        current_digest: set_digest(current),
        psi_threshold,
        sources,
        one_sided,
    }
}

fn group_by_source(rows: &[ScoredRow]) -> BTreeMap<String, Vec<&ScoredRow>> {
    let mut m: BTreeMap<String, Vec<&ScoredRow>> = BTreeMap::new();
    for row in rows {
        m.entry(row.source.clone()).or_default().push(row);
    }
    m
}

fn finite(xs: &[f64]) -> Vec<f64> {
    xs.iter().copied().filter(|x| x.is_finite()).collect()
}

/// Linear-interpolated quantile of an ascending slice.
fn quantile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let pos = q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A deterministic uniform generator; no dependency, the same rows every run.
    fn lcg(n: usize, seed: u64) -> Vec<f64> {
        let mut state = seed;
        (0..n)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                ((state >> 11) as f64) / ((1u64 << 53) as f64)
            })
            .collect()
    }

    fn rows(source: &str, scores: &[f64], positive: impl Fn(usize, f64) -> bool) -> Vec<ScoredRow> {
        scores
            .iter()
            .enumerate()
            .map(|(i, &s)| ScoredRow::new(source, s, positive(i, s)))
            .collect()
    }

    #[test]
    fn identical_sets_read_zero() {
        let set = rows("a", &lcg(200, 7), |i, _| i % 3 == 0);
        let report = compare(&set, &set);
        assert_eq!(report.reference_digest, report.current_digest);
        assert_eq!(report.sources.len(), 1);
        let source = &report.sources[0];
        assert_eq!(source.psi, Some(0.0), "the same scores in the same bins");
        assert_eq!(source.rank_auc_delta, Some(0.0));
        assert_eq!(report.verdict(), StabilityVerdict::Stable);
    }

    #[test]
    fn a_known_shift_raises_psi_and_a_better_ranking_raises_the_delta() {
        // Reference: n scores spread over 0..1, labels alternating (a coin).
        let base = lcg(1000, 11);
        let reference: Vec<ScoredRow> = base
            .iter()
            .enumerate()
            .map(|(i, &s)| ScoredRow::new("web", s, i % 2 == 0))
            .collect();
        // Current: the same scores pushed right by 0.3, and the label now agrees with the score,
        // so the ranking is strictly better.
        let current: Vec<ScoredRow> = base
            .iter()
            .map(|&s| ScoredRow::new("web", s + 0.3, s > 0.5))
            .collect();
        let report = compare(&reference, &current);
        let source = &report.sources[0];
        let psi = source.psi.expect("both sides have rows");
        assert!(
            psi > PSI_THRESHOLD,
            "PSI {psi} should be above {PSI_THRESHOLD}"
        );
        let delta = source.rank_auc_delta.expect("both sets carry both classes");
        assert!(delta > 0.0, "rank AUC delta {delta} should be positive");
        assert_eq!(report.verdict(), StabilityVerdict::Shift);
    }

    #[test]
    fn psi_is_zero_for_the_same_sample_and_grows_with_the_shift() {
        let a = lcg(500, 3);
        let b: Vec<f64> = a.iter().map(|x| x + 0.15).collect();
        let c: Vec<f64> = a.iter().map(|x| x + 0.6).collect();
        let same = psi(&a, &a).expect("non-empty");
        assert!(same.abs() < 1e-12, "identical samples: {same}");
        let small = psi(&a, &b).expect("non-empty");
        let large = psi(&a, &c).expect("non-empty");
        assert!(small > 0.0 && large > small, "{small} then {large}");
        assert!(psi(&[], &a).is_none());
        assert!(psi(&a, &[]).is_none());
        assert!(psi_with_bins(&a, &a, 0).is_none());
    }

    #[test]
    #[allow(clippy::assertions_on_constants)] // the constants ARE the contract this test pins
    fn a_constant_reference_reads_the_cap_not_zero() {
        // The reference has no spread: every quantile edge is the same value, so no bin
        // comparison is defined. A shifted current set must not read 0.0 ("no shift"), and an
        // identical one reads the same cap because PSI has nothing to compare there either.
        let reference = [0.5; 64];
        let identical = reference;
        let shifted = lcg(64, 5);
        assert_eq!(
            psi(&reference, &identical),
            Some(PSI_CONSTANT_REFERENCE_CAP),
            "a constant reference is not a zero PSI"
        );
        assert_eq!(
            psi(&reference, &shifted),
            Some(PSI_CONSTANT_REFERENCE_CAP),
            "a shifted current set against a constant reference"
        );
        assert_eq!(
            psi_with_bins(&reference, &shifted, 4),
            Some(PSI_CONSTANT_REFERENCE_CAP),
            "the cap is the same at an explicit bin count"
        );
        assert!(PSI_CONSTANT_REFERENCE_CAP > PSI_THRESHOLD);
        // The rank-AUC read is separate: it ranks within each set and never reads the
        // reference's spread, so all-tied scores stay a coin in both sets.
        let labels = [true, false, true, false];
        assert_eq!(rank_auc(&[0.5; 4], &labels), Some(0.5));
        assert_eq!(rank_auc(&[0.7; 4], &labels), Some(0.5));
    }

    #[test]
    fn a_constant_reference_source_is_reported_as_shifted() {
        let reference = rows("a", &[0.5; 32], |i, _| i % 2 == 0);
        let current = rows("a", &[0.6; 32], |i, _| i % 2 == 0);
        let report = compare(&reference, &current);
        let source = &report.sources[0];
        assert_eq!(source.psi, Some(PSI_CONSTANT_REFERENCE_CAP));
        assert!(source.shifted(PSI_THRESHOLD));
        assert_eq!(source.rank_auc_delta, Some(0.0), "the ranking is untouched");
        assert_eq!(report.verdict(), StabilityVerdict::Shift);
        let run = report.to_run("scores", 1);
        let psi_outcome = run
            .outcomes
            .iter()
            .find(|o| o.expectation == "stability:a.psi")
            .expect("the PSI outcome is in the run");
        assert!(!psi_outcome.passed, "the cap is above the threshold");
    }

    #[test]
    fn rank_auc_is_the_mann_whitney_area_with_ties_averaged() {
        // Perfect order, reversed order, and every score tied.
        assert_eq!(
            rank_auc(&[1.0, 2.0, 3.0, 4.0], &[false, false, true, true]),
            Some(1.0)
        );
        assert_eq!(
            rank_auc(&[1.0, 2.0, 3.0, 4.0], &[true, true, false, false]),
            Some(0.0)
        );
        assert_eq!(rank_auc(&[7.0; 4], &[true, false, true, false]), Some(0.5));
        // Hand-computed: positives at ranks 2 and 4 -> (6 - 3) / 4.
        assert_eq!(
            rank_auc(&[1.0, 2.0, 3.0, 4.0], &[false, true, false, true]),
            Some(0.75)
        );
        // Nothing to measure with one class or mismatched lengths.
        assert!(rank_auc(&[1.0, 2.0], &[true, true]).is_none());
        assert!(rank_auc(&[1.0], &[true, false]).is_none());
    }

    #[test]
    fn a_one_sided_source_is_named_never_scored() {
        let reference = rows("a", &[0.1, 0.2], |_, _| true);
        let current = rows("b", &[0.1, 0.2], |_, _| true);
        let report = compare(&reference, &current);
        assert!(report.sources.is_empty());
        assert_eq!(report.one_sided, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(report.verdict(), StabilityVerdict::Shift);
    }

    #[test]
    fn the_set_digest_ignores_order_and_reads_every_field() {
        let a = rows("a", &[0.1, 0.2, 0.3], |i, _| i == 0);
        let mut b = a.clone();
        b.reverse();
        assert_eq!(set_digest(&a), set_digest(&b), "row order is not identity");
        b[0].score += 1e-9;
        assert_ne!(set_digest(&a), set_digest(&b), "a score is identity");
        b[0].score = a[0].score;
        b[0].label = !b[0].label;
        assert_ne!(set_digest(&a), set_digest(&b), "a label is identity");
        b[0].label = a[0].label;
        b[0].source = "c".to_string();
        assert_ne!(set_digest(&a), set_digest(&b), "a source is identity");
    }

    #[test]
    fn a_report_becomes_a_validation_run() {
        let reference = rows("a", &[0.1, 0.2, 0.3, 0.4], |i, _| i % 2 == 0);
        let current = rows("a", &[0.2, 0.3, 0.4, 0.5], |i, _| i % 2 == 0);
        let report = compare(&reference, &current);
        let run = report.to_run("scores", 42);
        assert_eq!(run.suite_name, "stability");
        assert_eq!(run.dataset_digest, report.current_digest);
        assert_eq!(
            run.outcomes.len(),
            2 * report.sources.len() + report.one_sided.len() + 1
        );
        assert_eq!(run.finished_at, 42);
        // The thresholds are the run's configuration, so two reports at one threshold agree.
        let again = compare(&current, &reference).to_run("scores", 43);
        assert_eq!(run.config_digest, again.config_digest);
    }

    #[test]
    fn a_shift_becomes_a_structured_anomaly_record() {
        use crate::validation::AnomalyReason;
        let base = lcg(400, 21);
        let reference: Vec<ScoredRow> = base
            .iter()
            .map(|&s| ScoredRow::new("web", s, s > 0.5))
            .collect();
        let current: Vec<ScoredRow> = base
            .iter()
            .map(|&s| ScoredRow::new("web", s + 0.4, s > 0.5))
            .collect();
        let report = compare(&reference, &current);
        let run = report.to_run("scores", 1);
        let anomalies = run.anomalies();
        let shift = anomalies
            .iter()
            .find(|a| a.reason == AnomalyReason::DistributionShift)
            .expect("the shifted source is a distribution-shift record");
        assert_eq!(shift.path, "source:scores.web");
        assert_eq!(shift.severity, Severity::Warn);
        assert_eq!(shift.code(), "distribution_shift");
        let measured = shift
            .evidence
            .as_number("measured")
            .expect("the PSI is evidence");
        assert!(
            measured > PSI_THRESHOLD,
            "PSI {measured} is above {PSI_THRESHOLD}"
        );
        assert_eq!(shift.evidence.as_text("unit"), Some("psi"));
        assert!(!run.anomalies_by_severity(Severity::Warn).is_empty());
    }
}

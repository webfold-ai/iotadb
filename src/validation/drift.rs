//! Drift between two dataset versions: the distance, and how a report becomes a validation run.
//!
//! ## The distance, written down before it was implemented
//!
//! Every column is compared as a **probability distribution over its values plus a null mass**,
//! and the distance is the **total variation** distance, `TV(p, q) = ½ Σ |p_i − q_i|`, which is
//! in `[0, 1]` and is a metric:
//!
//! * **numeric column** (the profile has a [`DdSketch`] with `n > 0`): the non-null mass is
//!   spread over [`HISTOGRAM_BINS`] equal-width bins of the pooled range, each bin's mass being
//!   the share of [`QUANTILE_PROBES`] evenly spaced quantile probes that fall in it; the null
//!   fraction is the null mass.
//! * **categorical column**: the non-null mass is spread uniformly over the exact distinct set
//!   (the profile keeps it exactly); the null fraction is the null mass.
//! * **column present on one side only**, or its dominant type changed between numeric and
//!   non-numeric: distance `1.0`.
//!
//! The **pre-registered threshold is [`DRIFT_THRESHOLD`] = 0.25**: a column is drifted when its
//! TV distance is greater than the threshold, and the dataset drifts when any column does.
//! 0.25 means a quarter of the probability mass moved, which is a real change in shape and not
//! sampling wobble on the corpora these checks run on.
//!
//! The task allowed Jensen–Shannon as the alternative. TV was chosen because it is bounded,
//! needs no logarithms (so an empty bin is not a special case), and reads directly as "the share
//! of mass that moved".

use statfold::DdSketch;

use super::profile::{ColumnProfile, TableProfile};
use super::{ColumnType, Outcome, Severity, ValidationRun};
use crate::experiment::schema::sha256_hex;

/// The pre-registered distance threshold.
pub const DRIFT_THRESHOLD: f64 = 0.25;
/// The number of histogram bins for a numeric column.
pub const HISTOGRAM_BINS: usize = 32;
/// The number of quantile probes sampled from a numeric sketch.
pub const QUANTILE_PROBES: usize = 33;

/// What kind of comparison a column got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriftKind {
    /// Numeric histogram on both sides.
    Numeric,
    /// Distinct-set comparison.
    Categorical,
    /// Present on one side only.
    Missing,
    /// The dominant type changed between numeric and non-numeric.
    TypeChanged,
}

impl DriftKind {
    /// The kind's stable name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            DriftKind::Numeric => "numeric",
            DriftKind::Categorical => "categorical",
            DriftKind::Missing => "missing",
            DriftKind::TypeChanged => "type_changed",
        }
    }
}

/// The drift verdict for one column.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDrift {
    /// The column's name.
    pub column: String,
    /// The total-variation distance.
    pub distance: f64,
    /// How it was compared.
    pub kind: DriftKind,
    /// The old non-null fraction.
    pub old_not_null: f64,
    /// The new non-null fraction.
    pub new_not_null: f64,
}

/// The verdict for a dataset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriftVerdict {
    /// No column is over the threshold.
    Stable,
    /// At least one column is.
    Drift,
}

/// The comparison of two profiles.
#[derive(Clone, Debug, PartialEq)]
pub struct DriftReport {
    /// The old profile's manifest digest.
    pub old_digest: String,
    /// The new profile's manifest digest.
    pub new_digest: String,
    /// The threshold the verdict was taken at.
    pub threshold: f64,
    /// One entry per column, sorted by column name.
    pub columns: Vec<ColumnDrift>,
    /// The verdict.
    pub verdict: DriftVerdict,
}

impl DriftReport {
    /// The largest column distance (0 for an empty comparison).
    #[must_use]
    pub fn max_distance(&self) -> f64 {
        self.columns.iter().map(|c| c.distance).fold(0.0, f64::max)
    }
    /// The columns over the threshold.
    #[must_use]
    pub fn drifted(&self) -> Vec<&ColumnDrift> {
        self.columns
            .iter()
            .filter(|c| c.distance > self.threshold)
            .collect()
    }

    /// The report as a validation run: `dataset_digest` is the NEW version, `config_digest` is
    /// the digest of the expectation "unchanged from `<old manifest digest>`", and every column's
    /// distance is an outcome.
    #[must_use]
    pub fn to_run(&self, target: &str, started_at: u64) -> ValidationRun {
        let config_digest = sha256_hex(format!("unchanged from {}", self.old_digest).as_bytes());
        let mut outcomes = Vec::with_capacity(self.columns.len() + 1);
        for column in &self.columns {
            outcomes.push(Outcome {
                expectation: format!("column:{}.column_drift", column.column),
                target: format!("column:{target}.{}", column.column),
                expr: "column_drift".to_string(),
                severity: Severity::Warn,
                passed: column.distance <= self.threshold,
                measured: column.distance,
                unit: "distance".to_string(),
                detail: format!(
                    "{} distance {:.4} (threshold {:.4}); not-null {:.4} -> {:.4}",
                    column.kind.as_str(),
                    column.distance,
                    self.threshold,
                    column.old_not_null,
                    column.new_not_null
                ),
            });
        }
        outcomes.push(Outcome {
            expectation: format!("table:{target}.dataset_unchanged_from"),
            target: format!("table:{target}"),
            expr: "dataset_unchanged_from".to_string(),
            severity: Severity::Fail,
            passed: self.verdict == DriftVerdict::Stable,
            measured: self.max_distance(),
            unit: "distance".to_string(),
            detail: format!(
                "unchanged from {}: max distance {:.4} at threshold {}",
                self.old_digest,
                self.max_distance(),
                self.threshold
            ),
        });
        ValidationRun {
            target: target.to_string(),
            suite_name: "drift".to_string(),
            config_digest,
            dataset_digest: self.new_digest.clone(),
            started_at,
            finished_at: started_at,
            outcomes,
            type_anomalies: Vec::new(),
        }
    }
}

/// Compare two profiles at the pre-registered threshold.
#[must_use]
pub fn profile_diff(old: &TableProfile, new: &TableProfile) -> DriftReport {
    profile_diff_with_threshold(old, new, DRIFT_THRESHOLD)
}

/// Compare two profiles at an explicit threshold.
#[must_use]
pub fn profile_diff_with_threshold(
    old: &TableProfile,
    new: &TableProfile,
    threshold: f64,
) -> DriftReport {
    let mut names: Vec<&String> = old.columns.keys().chain(new.columns.keys()).collect();
    names.sort_unstable();
    names.dedup();
    let mut columns = Vec::with_capacity(names.len());
    for name in names {
        let drift = match (old.columns.get(name), new.columns.get(name)) {
            (Some(a), Some(b)) => column_distance(a, b),
            (Some(a), None) => ColumnDrift {
                column: name.clone(),
                distance: 1.0,
                kind: DriftKind::Missing,
                old_not_null: a.not_null_fraction(),
                new_not_null: 0.0,
            },
            (None, Some(b)) => ColumnDrift {
                column: name.clone(),
                distance: 1.0,
                kind: DriftKind::Missing,
                old_not_null: 0.0,
                new_not_null: b.not_null_fraction(),
            },
            (None, None) => unreachable!("a name came from one of the two profiles"),
        };
        columns.push(drift);
    }
    let verdict = if columns.iter().any(|c| c.distance > threshold) {
        DriftVerdict::Drift
    } else {
        DriftVerdict::Stable
    };
    DriftReport {
        old_digest: old.manifest_digest.clone(),
        new_digest: new.manifest_digest.clone(),
        threshold,
        columns,
        verdict,
    }
}

fn column_distance(a: &ColumnProfile, b: &ColumnProfile) -> ColumnDrift {
    let ta = a.dominant_type();
    let tb = b.dominant_type();
    let a_numeric = ta == ColumnType::Number && a.sketch.count() > 0;
    let b_numeric = tb == ColumnType::Number && b.sketch.count() > 0;
    let (distance, kind) = match (a_numeric, b_numeric) {
        (true, true) => (
            numeric_tv(
                &a.sketch,
                &b.sketch,
                a.not_null_fraction(),
                b.not_null_fraction(),
            ),
            DriftKind::Numeric,
        ),
        (false, false) => (categorical_tv(a, b), DriftKind::Categorical),
        _ => (1.0, DriftKind::TypeChanged),
    };
    ColumnDrift {
        column: a.column.clone(),
        distance,
        kind,
        old_not_null: a.not_null_fraction(),
        new_not_null: b.not_null_fraction(),
    }
}

fn numeric_tv(a: &DdSketch, b: &DdSketch, a_present: f64, b_present: f64) -> f64 {
    let probes = |s: &DdSketch| -> Vec<f64> {
        (0..QUANTILE_PROBES)
            .map(|i| i as f64 / (QUANTILE_PROBES - 1) as f64)
            .filter_map(|q| s.quantile(q))
            .collect()
    };
    let pa = probes(a);
    let pb = probes(b);
    if pa.is_empty() && pb.is_empty() {
        return (a_present - b_present).abs();
    }
    let lo = pa
        .iter()
        .chain(pb.iter())
        .copied()
        .fold(f64::INFINITY, f64::min);
    let hi = pa
        .iter()
        .chain(pb.iter())
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    let hist = |xs: &[f64]| -> [f64; HISTOGRAM_BINS] {
        let mut h = [0.0; HISTOGRAM_BINS];
        if xs.is_empty() {
            return h;
        }
        if hi <= lo {
            h[0] = 1.0;
            return h;
        }
        for x in xs {
            let mut bin = (((x - lo) / (hi - lo)) * HISTOGRAM_BINS as f64).floor() as isize;
            bin = bin.clamp(0, HISTOGRAM_BINS as isize - 1);
            h[bin as usize] += 1.0 / xs.len() as f64;
        }
        h
    };
    let ha = hist(&pa);
    let hb = hist(&pb);
    // The null mass is one more bin, so the comparison covers the whole profile, not only
    // the non-null shape.
    let mut tv = (a_present - b_present).abs();
    for i in 0..HISTOGRAM_BINS {
        tv += ((ha[i] * a_present) - (hb[i] * b_present)).abs();
    }
    0.5 * tv
}

fn categorical_tv(a: &ColumnProfile, b: &ColumnProfile) -> f64 {
    // `None` is the null mass; a real empty string is `Some("")`, so they cannot collide.
    let mass = |p: &ColumnProfile| -> std::collections::BTreeMap<Option<String>, f64> {
        let mut m = std::collections::BTreeMap::new();
        let present = p.not_null_fraction();
        if !p.distinct.is_empty() {
            let each = present / p.distinct.len() as f64;
            for v in &p.distinct {
                m.insert(Some(v.clone()), each);
            }
        }
        m.insert(None, 1.0 - present); // the null mass
        m
    };
    let ma = mass(a);
    let mb = mass(b);
    let mut keys: Vec<&Option<String>> = ma.keys().chain(mb.keys()).collect();
    keys.sort_unstable();
    keys.dedup();
    let mut tv = 0.0;
    for k in keys {
        tv += (ma.get(k).copied().unwrap_or(0.0) - mb.get(k).copied().unwrap_or(0.0)).abs();
    }
    0.5 * tv
}

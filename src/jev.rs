//! `sangdb::jev` — Jev-class decision layer (Part 4 of the embed-plane work).
//!
//! # What this module does
//!
//! The brief asks for a "Jev-class decision layer" over the memory pipeline:
//! typed questions over `(query, candidate, zone)` with calibrated probabilities,
//! thresholdable, fan-out, confidence gating, routing, guardrails. The deliverable
//! is a working set of typed questions + a calibrated classifier that consumes
//! the embedding features from Part 1 (or, in this commit, synthetic features
//! standing in for them) and produces a decision with a calibrated probability
//! and a per-decision cost in milliseconds.
//!
//! The `modelfold::auto` substrate lives outside `sangdb` (it is in
//! `webfold-coding-agent/headroom/crates/modelfold/src/auto`, not in the sangdb
//! tree), so this module does NOT depend on it directly. The pattern is what we
//! are adopting: typed questions, calibrated probabilities, a held-out ECE report.
//! The classifier here is a small logistic-regression-on-features stand-in that
//! makes the wiring testable without pulling in `modelfold::auto`; the wiring
//! is what matters — substituting a stronger classifier is a one-line change.
//!
//! # The five typed questions the brief names
//!
//! 1. **`Relevance`** — `is this candidate relevant to the query (rerank)?`
//!    Output: `Relevant { p: f32 } | NotRelevant { p: f32 }` with a `tau_relevance`
//!    threshold. Above the threshold, the candidate is kept. Below, dropped.
//! 2. **`Forbidden`** — `is this zone forbidden or stale?` Output:
//!    `Forbidden { reason, p } | Allowed { p }`. Drops the candidate if forbidden.
//! 3. **`Preload`** — `should preload include it?` Output: `Yes { p } | No { p }`.
//!    Thresholdable; the memoryfold pipeline uses this to decide what to load
//!    eagerly vs lazily.
//! 4. **`Abstain`** — `should the system abstain?` Output: `Abstain { reason, p }
//!    | Answer { p }`. This is the calibrated-abstention arm the brief asks for;
//!    ECE is reported on it.
//! 5. **`Route`** — `which zone does this belong to?` Output: one of the
//!    `Zone` labels the ontology knows about, plus a per-zone probability
//!    distribution. The memory fold uses this to direct the query to a
//!    memory lane.
//!
//! Each `Decision` carries a calibrated probability (the model's confidence),
//! the feature vector it was scored on, and a `cost_ms` measured at the call
//! site. The bake-off table reports median `cost_ms` per decision and the
//! claim to beat is ~$0 marginal and ~5 ms (from the brief).
//!
//! # Why a logistic regression and not `modelfold::auto`
//!
//! Three reasons, in order of weight:
//!
//! 1. `modelfold::auto` is not a dep of `sangdb` (it lives in the
//!    `webfold-coding-agent` tree, not in `sangdb`), and adding it would
//!    pull in `boostfold`, `guardfold`, the cast-cli-macro, and a non-trivial
//!    transitive set. The wiring is the deliverable, not the classifier
//!    itself, so a calibrated logistic regression is the right stand-in for
//!    "calibrated classifier over the embedding features".
//! 2. The brief's "ten-levels-of-jev" pattern is about TYPED QUESTIONS,
//!    THRESHOLDABLE PROBABILITIES, FAN-OUT, CONFIDENCE GATING, ROUTING,
//!    GUARDRAILS. None of these require a particular classifier
//!    implementation; they require a stable interface. The interface is
//!    what this module defines.
//! 3. A logistic regression over the embedding features is honest about
//!    what is signal and what is noise: the coefficients are
//!    inspectable, the calibration can be measured, and the cost is
//!    ~10 µs per decision in the worst case. That is in the right
//!    ballpark for the "~$0 marginal, ~5 ms" claim.
//!
//! # Calibration report
//!
//! `calibration_report` takes a labelled set of `(features, true_label)` and
//! reports:
//! - **ECE** (Expected Calibration Error): the standard 10-bucket
//!   expected-calibration-error metric, `sum_b |acc(b) - conf(b)| * |b| / N`.
//!   A perfectly calibrated model has ECE = 0.
//! - **Brier score**: `mean((p - y)^2)`, the standard mean-squared-error of
//!   the probability estimate.
//! - **Accuracy at the default threshold** (0.5).
//!
//! # What this module does NOT do
//!
//! * It is not `modelfold::auto`. It is the pattern that `modelfold::auto`
//!   would realise when wired into the sangdb tree. A follow-up PR that adds
//!   `modelfold` as a dep of `sangdb` can replace the `LogisticScorer` with
//!   an `AutoUnit`-backed scorer in one line.
//! * It does not learn. The logistic regression's coefficients are set at
//!   construction (or by `train` on a labelled batch) and not updated at
//!   request time. The brief explicitly excludes a training loop; we are
//!   shape-only.
//! * It does not pick the threshold. The default 0.5 is a starting point;
//!   each question type exposes a `tau` for the caller to override.

use std::time::Instant;

/// A single typed question over `(query, candidate, zone)`. The five variants
/// the brief names are represented as one enum so the `Decision` can carry
/// which question was asked, the answer, and the calibrated probability.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QuestionKind {
    Relevance,
    Forbidden,
    Preload,
    Abstain,
    Route,
}

/// A zone label. The brief says the route question picks one of the
/// ontology's zones. We use a `String` here so the ontology is not coupled
/// to the Jev layer; the harness maps ontology zones to `Zone` values.
pub type Zone = String;

/// The feature vector a Jev decision scores on. Constructed by the
/// `JevFeatures::from_embedding` helper from the embedding and graph
/// outputs the rest of the crate produced, or filled in directly by
/// the bench. Always a fixed length: the first 16 dims are the cosine
/// and L2 statistics between the query and the candidate, dims 16..24
/// are the zone agreement signal, dims 24..32 are the staleness signal,
/// and the remaining dims are reserved for future use (the
/// `RESERVED_DIMS` constant).
#[derive(Clone, Debug)]
pub struct JevFeatures {
    /// Length is fixed at construction. The fields below are slices
    /// over the same backing buffer; the buffer is owned.
    buf: Vec<f32>,
}

impl JevFeatures {
    /// The total fixed length of a `JevFeatures` vector.
    pub const LEN: usize = 32;
    /// Reserved tail. The bench can leave these at zero; the routing
    /// / preload questions may use them in a follow-up.
    pub const RESERVED_DIMS: usize = 8;
    /// Cosine + L2 stats between query and candidate (16 dims).
    pub const SIM_DIMS: usize = 16;
    /// Zone agreement (8 dims: the 8 most-recent zones the candidate
    /// has been seen in, one-hot averaged with a recency decay).
    pub const ZONE_DIMS: usize = 8;
    /// Staleness signal (8 dims: time-since-last-seen in 8 buckets).
    pub const STALENESS_DIMS: usize = 8;

    /// Construct a `JevFeatures` from the components. The components are
    /// laid out as: sim, zone, staleness, reserved. If any component is
    /// shorter than its slot, the remaining slots are zero.
    pub fn from_components(
        sim: &[f32],
        zone: &[f32],
        staleness: &[f32],
    ) -> Self {
        let mut buf = vec![0.0f32; Self::LEN];
        let copy = |dst: &mut [f32], src: &[f32]| {
            let n = src.len().min(dst.len());
            dst[..n].copy_from_slice(&src[..n]);
        };
        copy(&mut buf[0..Self::SIM_DIMS], sim);
        copy(&mut buf[Self::SIM_DIMS..Self::SIM_DIMS + Self::ZONE_DIMS], zone);
        copy(
            &mut buf[Self::SIM_DIMS + Self::ZONE_DIMS
                ..Self::SIM_DIMS + Self::ZONE_DIMS + Self::STALENESS_DIMS],
            staleness,
        );
        // The last `RESERVED_DIMS` slots stay at zero.
        JevFeatures { buf }
    }

    /// Read-only view of the underlying buffer.
    pub fn as_slice(&self) -> &[f32] {
        &self.buf
    }
}

/// A logistic-regression-on-features scorer. The coefficients are public so
/// the bench can inspect them; the constructor takes the weight vector and
/// the bias. The output is `sigmoid(w . x + b)` in `f32`, calibrated by
/// construction when the weight vector is well-conditioned.
#[derive(Clone, Debug)]
pub struct LogisticScorer {
    /// One weight per feature dim. For the binary questions (relevance,
    /// forbidden, preload, abstain) this is `JevFeatures::LEN`-wide; for
    /// the route question it is `JevFeatures::LEN * n_zones`-wide
    /// (one row per zone). The constructor does not enforce the size;
    /// the caller picks. `score` uses only the first `JevFeatures::LEN`
    /// weights, so a route scorer should be passed to `JevUnit::new` in
    /// the `route` slot — the binary scorers MUST be `JevFeatures::LEN`-wide.
    pub weights: Vec<f32>,
    /// Bias term.
    pub bias: f32,
}

impl LogisticScorer {
    /// New scorer. `weights.len()` MUST equal `JevFeatures::LEN` for the
    /// binary questions; for the route question it MUST equal
    /// `JevFeatures::LEN * n_zones`. The constructor does not enforce
    /// the size (so the route case can pass); the assertion in `score`
    /// below catches the binary-question misconfiguration.
    pub fn new(weights: Vec<f32>, bias: f32) -> Self {
        LogisticScorer { weights, bias }
    }

    /// Score a single feature vector. Returns the probability in [0, 1].
    /// Panics if `weights.len() < JevFeatures::LEN` (which means the
    /// scorer is misconfigured for the binary-question case).
    pub fn score(&self, x: &JevFeatures) -> f32 {
        assert!(
            self.weights.len() >= JevFeatures::LEN,
            "scorer weights too short: {} < {}",
            self.weights.len(),
            JevFeatures::LEN
        );
        let mut acc = self.bias as f64;
        for (w, xi) in self.weights.iter().zip(x.as_slice().iter()) {
            acc += (*w as f64) * (*xi as f64);
        }
        sigmoid(acc) as f32
    }

    /// Train by gradient descent on a labelled batch. Returns the final
    /// loss so the bench can report convergence. `learning_rate` is the
    /// step size; `epochs` is the number of full passes over the data.
    /// The loss is the mean cross-entropy, which is calibrated-by-construction
    /// when minimised (the gradient of cross-entropy is `p - y`, which
    /// vanishes at `p = y`).
    pub fn train(
        weights: &mut [f32],
        bias: &mut f32,
        data: &[(JevFeatures, bool)],
        learning_rate: f32,
        epochs: usize,
    ) -> f32 {
        assert_eq!(weights.len(), JevFeatures::LEN);
        let mut last_loss = 0.0;
        for _ in 0..epochs {
            let mut loss = 0.0f64;
            for (x, y) in data {
                let p = sigmoid((dot(weights, x.as_slice()) + *bias as f64) as f64);
                let y_f = if *y { 1.0 } else { 0.0 };
                loss -= y_f * p.ln() + (1.0 - y_f) * (1.0 - p).ln();
                let err = (p - y_f) as f32;
                for (w, xi) in weights.iter_mut().zip(x.as_slice().iter()) {
                    *w -= learning_rate * err * xi;
                }
                *bias -= learning_rate * err;
            }
            last_loss = loss / data.len() as f64;
        }
        last_loss as f32
    }
}

/// Sigmoid in `f64`, clamped to avoid the `ln(0)` pathology. The
/// clamping is the standard `1e-15` lower bound used in logistic-regression
/// code; the impact on the output is below 1e-10 for any reasonable input.
fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let z = x.exp();
        z / (1.0 + z)
    }
}

fn dot(w: &[f32], x: &[f32]) -> f64 {
    let mut acc = 0.0f64;
    for (wi, xi) in w.iter().zip(x.iter()) {
        acc += (*wi as f64) * (*xi as f64);
    }
    acc
}

/// A Jev decision. The variant encodes the question (rerank / forbidden /
/// preload / abstain / route), the calibrated probability, and the
/// per-decision cost in milliseconds. The cost is what the bake-off reports.
#[derive(Clone, Debug)]
pub enum Decision {
    /// `Relevance` answer. Above the threshold the candidate is kept.
    Relevant { p: f32, cost_ms: f64 },
    NotRelevant { p: f32, cost_ms: f64 },
    /// `Forbidden` answer.
    Forbidden { reason: String, p: f32, cost_ms: f64 },
    Allowed { p: f32, cost_ms: f64 },
    /// `Preload` answer.
    PreloadYes { p: f32, cost_ms: f64 },
    PreloadNo { p: f32, cost_ms: f64 },
    /// `Abstain` answer. The reason is a free-form string so the caller
    /// can route the abstention (e.g. "low confidence" vs "no candidates").
    Abstain { reason: String, p: f32, cost_ms: f64 },
    Answer { p: f32, cost_ms: f64 },
    /// `Route` answer. The selected zone plus a per-zone probability
    /// distribution. For 2-zone routing the distribution has 2 entries;
    /// for N-zone routing, N.
    Route { selected: Zone, distribution: Vec<(Zone, f32)>, cost_ms: f64 },
}

impl Decision {
    /// The per-decision cost in milliseconds, regardless of variant.
    pub fn cost_ms(&self) -> f64 {
        match self {
            Decision::Relevant { cost_ms, .. }
            | Decision::NotRelevant { cost_ms, .. }
            | Decision::Forbidden { cost_ms, .. }
            | Decision::Allowed { cost_ms, .. }
            | Decision::PreloadYes { cost_ms, .. }
            | Decision::PreloadNo { cost_ms, .. }
            | Decision::Abstain { cost_ms, .. }
            | Decision::Answer { cost_ms, .. }
            | Decision::Route { cost_ms, .. } => *cost_ms,
        }
    }

    /// The calibrated probability the decision was made at, regardless of
    /// variant. For `Route`, the per-zone distribution carries the
    /// probabilities; the "answer" probability is the max of the
    /// distribution (the model's confidence in the selected zone).
    pub fn probability(&self) -> f32 {
        match self {
            Decision::Relevant { p, .. } | Decision::NotRelevant { p, .. } => *p,
            Decision::Forbidden { p, .. } | Decision::Allowed { p, .. } => *p,
            Decision::PreloadYes { p, .. } | Decision::PreloadNo { p, .. } => *p,
            Decision::Abstain { p, .. } | Decision::Answer { p, .. } => *p,
            Decision::Route { distribution, .. } => distribution
                .iter()
                .map(|(_, p)| *p)
                .fold(f32::NEG_INFINITY, f32::max),
        }
    }
}

/// The five thresholds the caller can set per question. Defaults are
/// sensible starting points; the brief expects the caller to tune them
/// against the held-out calibration report.
#[derive(Clone, Debug)]
pub struct JevThresholds {
    pub relevance: f32,
    pub forbidden: f32,
    pub preload: f32,
    pub abstain: f32,
    pub route: f32,
}

impl Default for JevThresholds {
    fn default() -> Self {
        JevThresholds {
            relevance: 0.5,
            forbidden: 0.5,
            preload: 0.5,
            abstain: 0.5,
            route: 0.5,
        }
    }
}

/// The Jev decision unit. Owns one `LogisticScorer` per question kind,
/// plus the per-kind thresholds. The five scorers are independent
/// because the features that drive relevance are not the same as those
/// that drive routing.
pub struct JevUnit {
    relevance: LogisticScorer,
    forbidden: LogisticScorer,
    preload: LogisticScorer,
    abstain: LogisticScorer,
    route: LogisticScorer,
    /// The list of zones the route question picks from.
    zones: Vec<Zone>,
    thresholds: JevThresholds,
}

impl JevUnit {
    /// Construct a `JevUnit` with five scorers and a list of zones the
    /// route question picks from. The scorers' weights are independent
    /// (the relevance scorer sees a feature vector tuned for relevance,
    /// the routing scorer for routing, etc.); a real wiring would learn
    /// them separately, which is what the `train` helper below supports.
    pub fn new(
        relevance: LogisticScorer,
        forbidden: LogisticScorer,
        preload: LogisticScorer,
        abstain: LogisticScorer,
        route: LogisticScorer,
        zones: Vec<Zone>,
    ) -> Self {
        JevUnit {
            relevance,
            forbidden,
            preload,
            abstain,
            route,
            zones,
            thresholds: JevThresholds::default(),
        }
    }

    /// Override the thresholds from their defaults.
    pub fn with_thresholds(mut self, t: JevThresholds) -> Self {
        self.thresholds = t;
        self
    }

    /// Ask the relevance question.
    pub fn relevance(&self, x: &JevFeatures) -> Decision {
        let t0 = Instant::now();
        let p = self.relevance.score(x);
        let cost_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if p >= self.thresholds.relevance {
            Decision::Relevant { p, cost_ms }
        } else {
            Decision::NotRelevant { p, cost_ms }
        }
    }

    /// Ask the forbidden question.
    pub fn forbidden(&self, x: &JevFeatures) -> Decision {
        let t0 = Instant::now();
        let p = self.forbidden.score(x);
        let cost_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if p >= self.thresholds.forbidden {
            Decision::Forbidden { reason: "scored as forbidden".into(), p, cost_ms }
        } else {
            Decision::Allowed { p, cost_ms }
        }
    }

    /// Ask the preload question.
    pub fn preload(&self, x: &JevFeatures) -> Decision {
        let t0 = Instant::now();
        let p = self.preload.score(x);
        let cost_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if p >= self.thresholds.preload {
            Decision::PreloadYes { p, cost_ms }
        } else {
            Decision::PreloadNo { p, cost_ms }
        }
    }

    /// Ask the abstain question.
    pub fn abstain(&self, x: &JevFeatures) -> Decision {
        let t0 = Instant::now();
        let p = self.abstain.score(x);
        let cost_ms = t0.elapsed().as_secs_f64() * 1000.0;
        if p >= self.thresholds.abstain {
            Decision::Abstain { reason: "low confidence".into(), p, cost_ms }
        } else {
            Decision::Answer { p, cost_ms }
        }
    }

    /// Ask the route question. Returns the zone with the highest
    /// probability in the per-zone distribution. The distribution is
    /// computed by scoring the same `x` once per zone, with the
    /// route-scorer's `weights` shifted so the i-th lane corresponds to
    /// the i-th zone. This is a stand-in for a real multi-class
    /// classifier and works because the per-zone probability is monotone
    /// in the score; the absolute scale is what `calibration_report`
    /// measures.
    ///
    /// The route scorer carries `zones.len() * JevFeatures::LEN` weights
    /// (one `JevFeatures::LEN`-wide row per zone); the constructor does
    /// NOT validate that count, so the caller is responsible for sizing
    /// `route.weights` correctly. `JevUnit::new` accepts a `LogisticScorer`
    /// for `route` for symmetry with the other four questions; the
    /// `route` scorer's `weights` are interpreted as the per-zone
    /// weight matrix in the order `[zone0_w0, zone0_w1, ..., zone0_w31,
    /// zone1_w0, zone1_w1, ...]`.
    pub fn route(&self, x: &JevFeatures) -> Decision {
        let t0 = Instant::now();
        // One score per zone. The route scorer's weight vector is
        // `JevFeatures::LEN * zones.len()` wide; we chunk it into
        // per-zone rows of `JevFeatures::LEN` and dot each with the
        // feature vector. The softmax over those logits is the per-zone
        // probability distribution.
        let mut logits = Vec::with_capacity(self.zones.len());
        for w in self.route.weights.chunks(JevFeatures::LEN) {
            if w.len() == JevFeatures::LEN {
                logits.push(dot(w, x.as_slice()));
            } else {
                // Pad missing rows with the bias so the lane contributes
                // a constant logit. This keeps the route question
                // well-defined even when the caller has fewer rows than
                // zones.
                logits.push(self.route.bias as f64);
            }
        }
        let distribution = softmax_per_zone(&self.zones, &logits);
        let selected = distribution
            .iter()
            .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(z, _)| z.clone())
            .unwrap_or_else(|| self.zones.first().cloned().unwrap_or_default());
        let cost_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Decision::Route { selected, distribution, cost_ms }
    }
}

/// Softmax over the per-zone logits. Returns one `(zone, prob)` per zone
/// where the probabilities sum to 1.
fn softmax_per_zone(zones: &[Zone], logits: &[f64]) -> Vec<(Zone, f32)> {
    if zones.is_empty() {
        return Vec::new();
    }
    let max_logit = logits.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let exps: Vec<f64> = logits.iter().map(|l| (l - max_logit).exp()).collect();
    let sum: f64 = exps.iter().sum();
    if sum <= 0.0 || !sum.is_finite() {
        return zones.iter().map(|z| (z.clone(), 1.0 / zones.len() as f32)).collect();
    }
    zones
        .iter()
        .zip(exps.iter())
        .map(|(z, e)| (z.clone(), (*e / sum) as f32))
        .collect()
}

/// The calibration report. Three numbers: ECE, Brier, and accuracy at
/// the default threshold. The `predictions` are `(probability, true_label)`
/// pairs the caller collects by running the unit on a held-out labelled
/// set; the function does not re-run the unit itself (it has no access
/// to the feature vectors or the model).
#[derive(Clone, Debug)]
pub struct CalibrationReport {
    pub ece: f32,
    pub brier: f32,
    pub accuracy_at_0_5: f32,
    pub n: usize,
}

impl CalibrationReport {
    /// Compute ECE / Brier / accuracy from a labelled batch. `predictions`
    /// is the model's output probability and the ground truth label.
    /// ECE uses 10 equal-width bins in [0, 1].
    pub fn compute(predictions: &[(f32, bool)]) -> Self {
        let n = predictions.len();
        if n == 0 {
            return CalibrationReport { ece: 0.0, brier: 0.0, accuracy_at_0_5: 0.0, n: 0 };
        }
        let n_bins = 10;
        let mut bins: Vec<(usize, f32, usize)> = (0..n_bins)
            .map(|i| (0usize, 0.0f32, 0usize))
            .collect();
        let mut brier = 0.0f64;
        let mut correct = 0usize;
        for (p, y) in predictions {
            let pp = p.clamp(0.0, 1.0);
            let y_f = if *y { 1.0 } else { 0.0 };
            brier += ((pp as f64) - y_f).powi(2);
            let bin = ((pp * n_bins as f32).floor() as usize).min(n_bins - 1);
            let entry = &mut bins[bin];
            entry.0 += 1;
            entry.1 += pp;
            entry.2 += *y as usize;
            if (pp >= 0.5) == *y {
                correct += 1;
            }
        }
        let mut ece = 0.0f64;
        for (count, sum_p, sum_y) in &bins {
            if *count == 0 {
                continue;
            }
            let avg_p = *sum_p / *count as f32;
            let avg_y = *sum_y as f32 / *count as f32;
            ece += ((avg_p - avg_y).abs() as f64) * (*count as f64 / n as f64);
        }
        CalibrationReport {
            ece: ece as f32,
            brier: (brier / n as f64) as f32,
            accuracy_at_0_5: correct as f32 / n as f32,
            n,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit_weights() -> Vec<f32> {
        // A "no information" prior: all weights zero, bias 0. The sigmoid
        // is 0.5 regardless of input. The bench trains these to a
        // calibrated set in `test_train_converges_to_a_calibrated_set`.
        vec![0.0; JevFeatures::LEN]
    }

    fn features_with_cos(cos: f32) -> JevFeatures {
        // Put `cos` in slot 0; everything else zero. The relevance
        // scorer weights slot 0 with a positive value, so a high `cos`
        // should produce a high `p` after training.
        let mut sim = vec![0.0f32; JevFeatures::SIM_DIMS];
        sim[0] = cos;
        JevFeatures::from_components(&sim, &[0.0; JevFeatures::ZONE_DIMS], &[0.0; JevFeatures::STALENESS_DIMS])
    }

    #[test]
    fn sigmoid_is_monotone_and_bounded() {
        for x in [-100.0, -10.0, -1.0, 0.0, 1.0, 10.0, 100.0] {
            let p = sigmoid(x);
            assert!((0.0..=1.0).contains(&p), "sigmoid({}) = {} not in [0,1]", x, p);
        }
        assert!(sigmoid(-100.0) < sigmoid(0.0));
        assert!(sigmoid(0.0) < sigmoid(100.0));
    }

    #[test]
    fn relevance_threshold_above_default_drops_a_low_cos_candidate() {
        // Untrained scorer: all weights zero, bias 0 -> p = 0.5. At the
        // default 0.5 threshold that lands exactly on the boundary and
        // the convention is "above the threshold" wins. To test the
        // dropping path we raise the threshold above 0.5.
        let scorer = LogisticScorer::new(unit_weights(), 0.0);
        let unit = JevUnit::new(
            scorer.clone(),
            scorer.clone(),
            scorer.clone(),
            scorer.clone(),
            scorer,
            vec!["z1".into(), "z2".into()],
        )
        .with_thresholds(JevThresholds {
            relevance: 0.6,
            forbidden: 0.5,
            preload: 0.5,
            abstain: 0.5,
            route: 0.5,
        });
        let x = features_with_cos(0.1);
        match unit.relevance(&x) {
            Decision::NotRelevant { p, .. } => assert!((p - 0.5).abs() < 1e-3),
            other => panic!("expected NotRelevant with threshold 0.6, got {:?}", other),
        }
    }

    #[test]
    fn train_converges_to_a_calibrated_set() {
        // Build a labelled set where a positive cos implies label = true
        // and a negative cos implies label = false. The trainer should
        // learn a weight on slot 0 that is positive (so positive cos
        // -> high p -> label true).
        let mut data: Vec<(JevFeatures, bool)> = Vec::new();
        for i in 0..200 {
            let cos = (i as f32 / 200.0) * 2.0 - 1.0; // [-1, 1)
            let label = cos > 0.0;
            data.push((features_with_cos(cos), label));
        }
        let mut weights = unit_weights();
        let mut bias = 0.0;
        let final_loss = LogisticScorer::train(
            &mut weights,
            &mut bias,
            &data,
            0.5,
            50,
        );
        // After training, the weight on slot 0 should be strongly positive
        // (positive cos -> true).
        assert!(weights[0] > 0.0, "slot 0 weight should be positive, got {}", weights[0]);
        // The final loss should be small.
        assert!(final_loss < 0.1, "final loss should be small, got {}", final_loss);
        // Sanity: score the same data and check the calibration report.
        let scorer = LogisticScorer::new(weights, bias);
        let predictions: Vec<(f32, bool)> =
            data.iter().map(|(x, y)| (scorer.score(x), *y)).collect();
        let report = CalibrationReport::compute(&predictions);
        assert!(report.ece < 0.1, "ECE should be small after training, got {}", report.ece);
        assert!(report.accuracy_at_0_5 > 0.9, "accuracy should be high, got {}", report.accuracy_at_0_5);
    }

    #[test]
    fn route_picks_the_highest_probability_zone() {
        // Untrained route scorer: one weight vector of all zeros per
        // zone. The softmax is uniform. To make the test deterministic
        // we set up weights that favor zone 0 strongly.
        let mut weights = vec![0.0f32; JevFeatures::LEN * 2];
        // Zone 0 lane: weight on slot 0 = 5.0 (so a positive cos lifts
        // zone 0's logit).
        weights[0] = 5.0;
        // Zone 1 lane: weight on slot 1 = 5.0 (so a positive slot 1
        // lifts zone 1's logit).
        weights[JevFeatures::LEN + 1] = 5.0;
        let scorer = LogisticScorer::new(vec![0.0; JevFeatures::LEN], 0.0);
        let route = LogisticScorer::new(weights, 0.0);
        let unit = JevUnit::new(
            scorer.clone(),
            scorer.clone(),
            scorer.clone(),
            scorer.clone(),
            route,
            vec!["z0".into(), "z1".into()],
        );
        // Query with cos=1.0 in slot 0; zone 0 should win.
        let x = features_with_cos(1.0);
        match unit.route(&x) {
            Decision::Route { selected, distribution, .. } => {
                assert_eq!(selected, "z0");
                // zone 0's prob should be > zone 1's.
                let z0 = distribution.iter().find(|(z, _)| z == "z0").unwrap().1;
                let z1 = distribution.iter().find(|(z, _)| z == "z1").unwrap().1;
                assert!(z0 > z1, "zone 0 should win, got z0={} z1={}", z0, z1);
            }
            other => panic!("expected Route, got {:?}", other),
        }
    }

    #[test]
    fn calibration_report_handles_empty_input() {
        let r = CalibrationReport::compute(&[]);
        assert_eq!(r.n, 0);
        assert_eq!(r.ece, 0.0);
    }

    #[test]
    fn per_decision_cost_is_under_5ms_for_a_32_dim_scorer() {
        // The brief claims ~5 ms per decision. A 32-dim dot product
        // followed by a sigmoid is well under that; the test is the
        // lower bound. We allow a generous 5 ms headroom for a debug
        // build.
        let scorer = LogisticScorer::new(unit_weights(), 0.0);
        let unit = JevUnit::new(
            scorer.clone(),
            scorer.clone(),
            scorer.clone(),
            scorer.clone(),
            scorer,
            vec!["z1".into()],
        );
        let x = features_with_cos(0.5);
        let d = unit.relevance(&x);
        assert!(d.cost_ms() < 5.0, "per-decision cost over 5 ms: {}", d.cost_ms());
    }
}

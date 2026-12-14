//! Algorithm 2 of RRSI — the selection side, as pure functions
//! (`rrsi/selection.py`).
//!
//! For every screened candidate `H'` with measurement `(S', C')`:
//!
//! ```text
//!   Delta S = S' - S_t,   Delta C = (C' - C_t) / C_t
//!   c = [ Delta C <= beta0 + beta1 * Delta S ]   if Delta S > delta  (Eq. tokenbudget)
//!       [ w_s Delta S - w_c Delta C + w_n nu > 0 ]                  otherwise
//!   admissible iff  S' >= S* - delta  and  c  (and every domain guard holds)
//!   H_{t+1} = argmax_{H' admissible} S', or H_t if none is admissible
//!   S*      = max(S*, S_{t+1})
//! ```
//!
//! What this module owns:
//! - The noise-adjusted floor (`S' >= S* - delta`). The threshold
//!   `delta` is the split-conformal quantile produced by
//!   [`memoryfold::auto::rrsi::evaluate::Evaluator::from_calibration`] over the witnesses'
//!   leave-one-out scores — RRSI's `delta` IS Webfold's conformal
//!   threshold (ADR-0014 / RRSI §3.2). The selection module reads a
//!   precomputed `delta` from the config; the calibration that produces
//!   it lives in [`memoryfold::auto::rrsi::evaluate`] / the caller.
//! - The cost rule (Eq. tokenbudget) and the within-band shaped rule
//!   (Alg. 2 line 5) — exact port of `rrsi.selection.cost_rule`.
//! - The argmax over admissible candidates and the per-candidate
//!   [`Decision`] record.
//!
//! What this module does NOT own:
//! - The candidate lifecycle (proposal, screening, evaluation) — those
//!   are [`memoryfold::auto::rrsi::propose`], [`memoryfold::auto::rrsi::critic`],
//!   [`memoryfold::auto::rrsi::evaluate`].
//! - The git plumbing (worktree, branch, fast-forward) — RRSI's
//!   `gitops.py` lives outside this crate.

// Paper notation: `Delta S`, `Delta C`, `S'`, `C'`, `S*`. The Rust
// convention is snake_case; the JSONL audit trail and the selection
// reason strings use these symbols verbatim so a post-hoc auditor can
// diff against the paper without a translation layer.
#![allow(non_snake_case)]

use std::collections::HashMap;

use crate::memory::auto::rrsi::components::{novelty as novelty_fn, Component};
use crate::memory::auto::rrsi::evaluate::PairedCounts;

/// The hyperparameter surface of the selection side — Eq. (tokenbudget),
/// Eq. (within-band), and the noise band `delta`. Field names follow the
/// paper's symbols so a reader of §3.3 can map them in one glance.
///
/// `delta` is the empirical noise band. RRSI's calibration routine
/// (`rrsi/calibrate.py`) sets this to `z * sd_null(Delta S)` over
/// repeated baseline evaluations; here it is the
/// [`memoryfold::auto::rrsi::evaluate::Evaluator::from_calibration`] threshold (ADR-0014), so
/// `delta` is a split-conformal quantile over the witnesses' own
/// leave-one-out nearest-neighbor distances. The semantic upgrade is
/// conditional on exchangeability with the witnesses; OOD inputs fail
/// toward trip — same rule the runtime uses to deopt, same rule the
/// selection side uses to refuse.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectionConfig {
    /// Empirical noise band — the split-conformal threshold. The
    /// noise-adjusted floor is `S* - delta`. Must be `>= 0`.
    pub delta: f64,
    /// `beta0` — the L1 cost rule's intercept: token-cost change
    /// admitted for free, regardless of `Delta S`. `0.10` is RRSI's
    /// default (a 10% relative cost increase is "free").
    pub beta0: f64,
    /// `beta1` — the L1 cost rule's slope: how much relative cost
    /// change a +1pp `Delta S` buys. `40.0` is RRSI's default
    /// (`+1pp` ⇒ up to `+40%` relative cost).
    pub beta1: f64,
    /// `w_s` — within-band shaped rule's weight on `Delta S`.
    /// `100.0` is RRSI's default (scores are in `[0,1]`; `Delta S`
    /// is in `[-1, 1]`).
    pub w_s: f64,
    /// `w_c` — within-band shaped rule's weight on `-Delta C`.
    /// `15.0` is RRSI's default (penalizes a relative cost increase).
    pub w_c: f64,
    /// `w_n` — within-band shaped rule's weight on novelty `nu`. `0.5`
    /// is RRSI's default (a small tie-breaker in favor of structural
    /// firsts — measured, not aspirational).
    pub w_n: f64,
    /// The paired acceptance gate (M4). `None` is the default: the
    /// single-evaluation path is unchanged, and the gate is only
    /// consulted by [`select_round_with_evidence`] when it is set.
    pub paired_gate: Option<PairedGate>,
    /// The development-set resolution guard (M10): the minimum number of
    /// questions a step must be measured on before a gain smaller than
    /// the split's `2 sigma` band is treated as evidence. `None` is the
    /// default (guard off).
    pub min_resolution_n: Option<usize>,
}

impl Default for SelectionConfig {
    fn default() -> Self {
        Self {
            delta: 0.005,
            beta0: 0.10,
            beta1: 40.0,
            w_s: 100.0,
            w_c: 15.0,
            w_n: 0.5,
            paired_gate: None,
            min_resolution_n: None,
        }
    }
}

/// The paired acceptance gate (M4): a candidate is admissible only when
/// its *stable* repairs outnumber its *stable* regressions by at least
/// `min_net`, and when `z = (f - b) / sqrt(f + b)` clears `min_z`.
///
/// Fragile questions are excluded on both sides by construction: the
/// counts come from [`PairedCounts`], which only counts transitions
/// where the parent and the candidate are both stable.
#[derive(Debug, Clone, PartialEq)]
pub struct PairedGate {
    /// Minimum stable net gain `f - b`.
    pub min_net: isize,
    /// Minimum `z = (f - b) / sqrt(f + b)`.
    pub min_z: f64,
}

/// What a [`PairedGate`] measured for one candidate.
#[derive(Debug, Clone, PartialEq)]
pub struct PairedGateReport {
    pub repairs: usize,
    pub regressions: usize,
    /// `f - b`.
    pub net: isize,
    /// `(f - b) / sqrt(f + b)`; `0.0` when `f + b == 0` (undefined, and
    /// reported as a refusal rather than a division).
    pub z: f64,
    pub min_net: isize,
    pub min_z: f64,
    /// The split's `2 sigma` band, when the caller measured one.
    pub resolution_2sigma: Option<f64>,
    pub passed: bool,
    /// The structured refusal, empty when `passed`.
    pub reason: String,
}

impl PairedGate {
    /// Apply the gate to one candidate's stable counts.
    ///
    /// `f + b == 0` is a refusal, never a pass: with no stable
    /// transition there is nothing to divide by, and a candidate whose
    /// apparent gain is entirely fragile must not be accepted on it.
    #[must_use]
    pub fn evaluate(
        &self,
        repairs: usize,
        regressions: usize,
        resolution_2sigma: Option<f64>,
    ) -> PairedGateReport {
        let f = repairs as f64;
        let b = regressions as f64;
        let net = repairs as isize - regressions as isize;
        let transitions = f + b;
        let z = if transitions > 0.0 {
            (f - b) / transitions.sqrt()
        } else {
            0.0
        };
        let band = resolution_2sigma
            .map(|r| format!(", resolution_2sigma {r:.4}"))
            .unwrap_or_default();
        let (passed, reason) = if transitions == 0.0 {
            (
                false,
                format!(
                    "paired gate refused: no stable transitions \
                     (repairs {repairs} + regressions {regressions} = 0), \
                     z undefined{band}"
                ),
            )
        } else if net < self.min_net {
            (
                false,
                format!(
                    "paired gate refused: net {net} < min_net {}{band} \
                     (repairs {repairs}, regressions {regressions}, z {z:.4})",
                    self.min_net
                ),
            )
        } else if z < self.min_z {
            (
                false,
                format!(
                    "paired gate refused: z {z:.4} < min_z {}{band} \
                     (repairs {repairs}, regressions {regressions})",
                    self.min_z
                ),
            )
        } else {
            (
                true,
                format!(
                    "paired gate passed: net {net} >= min_net {}, \
                     z {z:.4} >= min_z {}{band} \
                     (repairs {repairs}, regressions {regressions})",
                    self.min_net, self.min_z
                ),
            )
        };
        PairedGateReport {
            repairs,
            regressions,
            net,
            z,
            min_net: self.min_net,
            min_z: self.min_z,
            resolution_2sigma,
            passed,
            reason,
        }
    }
}

/// The development-set resolution of a measured gain (M10).
///
/// With `n` questions and a per-question no-edit flip rate `rho`, the
/// score difference of two evaluations of the same system has standard
/// deviation `sigma = sqrt(rho / n)`, so the `2 sigma` band is
/// `2 * sqrt(rho / n)`. An effect `delta` needs `n >= 4 rho / delta^2`
/// questions to be resolved at that band.
#[derive(Debug, Clone, PartialEq)]
pub struct ResolutionReport {
    /// Questions measured.
    pub n: usize,
    /// The no-edit flip rate the band is computed from.
    pub rho: f64,
    /// The effect size to resolve.
    pub delta: f64,
    /// `sqrt(rho / n)`.
    pub sigma: f64,
    /// `2 sigma`.
    pub resolution_2sigma: f64,
    /// `ceil(4 rho / delta^2)`; `usize::MAX` when `delta <= 0`.
    pub min_n: usize,
}

impl ResolutionReport {
    /// Measure the resolution of a split.
    #[must_use]
    pub fn compute(n: usize, rho: f64, delta: f64) -> Self {
        let rho = rho.max(0.0);
        let sigma = if n == 0 {
            f64::INFINITY
        } else {
            (rho / n as f64).sqrt()
        };
        let min_n = if delta > 0.0 {
            (4.0 * rho / (delta * delta)).ceil() as usize
        } else {
            usize::MAX
        };
        ResolutionReport {
            n,
            rho,
            delta,
            sigma,
            resolution_2sigma: 2.0 * sigma,
            min_n,
        }
    }

    /// Whether the split is big enough to resolve `delta`.
    #[must_use]
    pub fn resolved(&self) -> bool {
        self.n >= self.min_n
    }
}

/// Everything the paired path measures for one candidate: its stable
/// repair / regression counts and, when measured, the split's
/// resolution.
#[derive(Debug, Clone, PartialEq)]
pub struct PairedEvidence {
    pub counts: PairedCounts,
    pub resolution: Option<ResolutionReport>,
}

impl PairedEvidence {
    /// Evidence from counts alone.
    #[must_use]
    pub fn from_counts(counts: PairedCounts) -> Self {
        Self {
            counts,
            resolution: None,
        }
    }

    /// Attach the split's resolution report.
    #[must_use]
    pub fn with_resolution(mut self, resolution: ResolutionReport) -> Self {
        self.resolution = Some(resolution);
        self
    }
}

/// One candidate's measurement plus its decision. Mirrors
/// `rrsi.selection.Decision` field-for-field so a JSON dump is
/// directly comparable.
#[derive(Debug, Clone, PartialEq)]
pub struct Decision {
    pub variant: String,
    pub admissible: bool,
    pub reason: String,
    pub S: Option<f64>,
    pub C: Option<f64>,
    pub delta_S: Option<f64>,
    pub delta_C: Option<f64>,
    pub novelty: usize,
    pub guards: Vec<String>,
}

/// The cost rule, `c` of Algorithm 2 line 5.
///
/// Two branches:
/// - `Delta S > delta`: the L1 cost budget is `beta0 + beta1 * Delta S`;
///   the candidate passes iff `Delta C <= budget`.
/// - `Delta S <= delta`: the shaped rule
///   `w_s * Delta S - w_c * Delta C + w_n * nu > 0` decides.
///
/// Returns `(ok, reason)` — `reason` is the human-readable
/// `cost_rule`'s trace (RRSI prints it verbatim; we do the same so a
/// post-hoc audit can reproduce the rule's decision bit-for-bit).
pub fn cost_rule(
    delta_S: f64,
    delta_C: f64,
    nov: usize,
    delta: f64,
    cfg: &SelectionConfig,
) -> (bool, String) {
    if delta_S > delta {
        let budget = cfg.beta0 + cfg.beta1 * delta_S;
        let ok = delta_C <= budget;
        (
            ok,
            format!(
                "gain {delta_S:+.4} > delta {delta:.4}; cost change \
                 {delta_C:+.3} {} budget {budget:.3} \
                 (beta0 {beta0} + beta1 {beta1} * dS)",
                if ok { "<=" } else { ">" },
                beta0 = cfg.beta0,
                beta1 = cfg.beta1,
            ),
        )
    } else {
        let shaped = cfg.w_s * delta_S - cfg.w_c * delta_C + cfg.w_n * nov as f64;
        let ok = shaped > 0.0;
        let cmp = if ok { ">" } else { "<=" };
        (
            ok,
            format!(
                "gain {delta_S:+.4} within delta {delta:.4}; shaped \
                 {w_s}*dS - {w_c}*dC + {w_n}*nu = {shaped:+.4} \
                 {cmp} 0 (nu={nov})",
                w_s = cfg.w_s,
                w_c = cfg.w_c,
                w_n = cfg.w_n,
            ),
        )
    }
}

/// Judge one candidate against the incumbent + the noise-adjusted
/// floor + the cost rule + the domain guards. Returns a [`Decision`]
/// the [`select_round`] aggregator uses to pick the winner.
#[allow(clippy::too_many_arguments)]
pub fn judge(
    variant: &str,
    candidate_S: Option<f64>,
    candidate_C: Option<f64>,
    incumbent_S: f64,
    incumbent_C: Option<f64>,
    candidate_components: &[Component],
    S_star: f64,
    delta: f64,
    cfg: &SelectionConfig,
    incumbent_counts: &HashMap<Component, usize>,
    guards: &[String],
) -> Decision {
    let (Some(S), C) = (candidate_S, candidate_C) else {
        return Decision {
            variant: variant.to_owned(),
            admissible: false,
            reason: "not evaluated".to_owned(),
            S: None,
            C: None,
            delta_S: None,
            delta_C: None,
            novelty: 0,
            guards: Vec::new(),
        };
    };
    let delta_S = S - incumbent_S;
    let delta_C = relative_cost_change(C, incumbent_C);
    let nov = novelty_fn(candidate_components, incumbent_counts);

    // Noise-adjusted floor: S' >= S* - delta. RRSI's `delta` is the
    // split-conformal quantile (ADR-0014); we do NOT re-derive it
    // here — the caller passes the calibrated value.
    let floor = S_star - delta;
    if S < floor {
        return Decision {
            variant: variant.to_owned(),
            admissible: false,
            reason: format!(
                "below noise-adjusted floor: S' {S:.4} < S* {S_star:.4} - delta {delta:.4}"
            ),
            S: Some(S),
            C,
            delta_S: Some(delta_S),
            delta_C: Some(delta_C),
            novelty: nov,
            guards: Vec::new(),
        };
    }
    let (ok, why) = cost_rule(delta_S, delta_C, nov, delta, cfg);
    if !ok {
        return Decision {
            variant: variant.to_owned(),
            admissible: false,
            reason: format!("cost rule failed: {why}"),
            S: Some(S),
            C,
            delta_S: Some(delta_S),
            delta_C: Some(delta_C),
            novelty: nov,
            guards: Vec::new(),
        };
    }
    if !guards.is_empty() {
        return Decision {
            variant: variant.to_owned(),
            admissible: false,
            reason: format!("domain guard violated: {}", guards.join("; ")),
            S: Some(S),
            C,
            delta_S: Some(delta_S),
            delta_C: Some(delta_C),
            novelty: nov,
            guards: guards.to_vec(),
        };
    }
    Decision {
        variant: variant.to_owned(),
        admissible: true,
        reason: format!("admissible: {why}"),
        S: Some(S),
        C,
        delta_S: Some(delta_S),
        delta_C: Some(delta_C),
        novelty: nov,
        guards: Vec::new(),
    }
}

/// Aggregate [`judge`] across every candidate in a round and pick the
/// winner by argmax over `S'` — Algorithm 2 line 7.
///
/// `incumbent` is `H_t`'s evaluation; `S_star` is the running maximum
/// of `S` over `H_0..H_t`. `incumbent_counts` is the per-component
/// counts of accepted edits currently in the incumbent (input to the
/// novelty term). `guard_fn` is the domain's non-compensatory guard
/// function — return an empty `Vec` to skip.
///
/// Returns `(winner variant or None, all decisions)`. A `None` winner
/// means no candidate cleared every gate — the incumbent stands.
#[allow(clippy::too_many_arguments)] // the paper's selection inputs, one parameter each
pub fn select_round<F>(
    candidates: &[CandidateMeasurement],
    incumbent_S: f64,
    incumbent_C: Option<f64>,
    S_star: f64,
    delta: f64,
    cfg: &SelectionConfig,
    incumbent_counts: &HashMap<Component, usize>,
    guard_fn: F,
) -> (Option<String>, Vec<Decision>)
where
    F: Fn(f64, Option<f64>) -> Vec<String>,
{
    let (winner, decisions, _paired) = select_round_with_evidence(
        candidates,
        incumbent_S,
        incumbent_C,
        S_star,
        delta,
        cfg,
        incumbent_counts,
        guard_fn,
        None,
    );
    (winner, decisions)
}

/// Judge one candidate, then apply the paired acceptance gate (M4) and
/// the development-set resolution guard (M10) when the config enables
/// them. Returns the [`Decision`] plus the gate's report (`None` when the
/// gate is off).
///
/// With `cfg.paired_gate == None` and `cfg.min_resolution_n == None`
/// this is exactly [`judge`] with a `None` report: the default path is
/// unchanged.
#[allow(clippy::too_many_arguments)]
pub fn judge_with_evidence(
    variant: &str,
    candidate_S: Option<f64>,
    candidate_C: Option<f64>,
    incumbent_S: f64,
    incumbent_C: Option<f64>,
    candidate_components: &[Component],
    S_star: f64,
    delta: f64,
    cfg: &SelectionConfig,
    incumbent_counts: &HashMap<Component, usize>,
    guards: &[String],
    evidence: Option<&PairedEvidence>,
) -> (Decision, Option<PairedGateReport>) {
    let mut decision = judge(
        variant,
        candidate_S,
        candidate_C,
        incumbent_S,
        incumbent_C,
        candidate_components,
        S_star,
        delta,
        cfg,
        incumbent_counts,
        guards,
    );
    if !decision.admissible {
        return (decision, None);
    }

    let resolution_2sigma = evidence
        .and_then(|e| e.resolution.as_ref())
        .map(|r| r.resolution_2sigma);

    let mut report = None;
    if let Some(gate) = &cfg.paired_gate {
        let Some(evidence) = evidence else {
            // Fail toward refusal: a gate with nothing to read cannot
            // prove stability, and an unmeasured candidate is never
            // accepted on an unmeasured gate.
            decision.admissible = false;
            decision.reason =
                "paired gate refused: enabled but no paired evidence recorded".to_owned();
            return (decision, report);
        };
        let r = gate.evaluate(
            evidence.counts.repairs.len(),
            evidence.counts.regressions.len(),
            resolution_2sigma,
        );
        if !r.passed {
            decision.admissible = false;
            decision.reason = r.reason.clone();
        }
        report = Some(r);
    }

    if decision.admissible {
        if let (Some(required_n), Some(evidence)) = (cfg.min_resolution_n, evidence) {
            if let Some(resolution) = &evidence.resolution {
                let gain = decision.delta_S.unwrap_or(0.0).abs();
                if resolution.n < required_n && gain < resolution.resolution_2sigma {
                    decision.admissible = false;
                    decision.reason = format!(
                        "below development-set resolution: |Delta S| {gain:.4} < \
                         2 sigma {:.4} (N {} < N_min {required_n}, rho {:.4})",
                        resolution.resolution_2sigma, resolution.n, resolution.rho
                    );
                }
            }
        }
    }

    (decision, report)
}

/// One candidate as the selection side measures it: variant label,
/// measured score `S'`, measured cost `C'`, and the components its edits
/// touched.
pub type CandidateMeasurement = (String, Option<f64>, Option<f64>, Vec<Component>);

/// The paired evidence of a round, keyed by candidate variant.
pub type PairedEvidenceMap = HashMap<String, PairedEvidence>;

/// Everything a paired round produces: the winner, each candidate's
/// [`Decision`] in candidate order, and the paired-gate report for each
/// candidate that reached the gate (in the same order).
pub type PairedRound = (Option<String>, Vec<Decision>, Vec<Option<PairedGateReport>>);

/// [`select_round`] with the paired path enabled: each candidate may
/// carry [`PairedEvidence`], and the paired acceptance gate (M4) and
/// resolution guard (M10) are applied *before* the argmax when
/// `cfg` enables them.
///
/// Returns the winner, the per-candidate decisions (in candidate order)
/// and, in the same order, the paired-gate report for each candidate
/// that reached the gate.
#[allow(clippy::too_many_arguments)]
pub fn select_round_with_evidence<F>(
    candidates: &[CandidateMeasurement],
    incumbent_S: f64,
    incumbent_C: Option<f64>,
    S_star: f64,
    delta: f64,
    cfg: &SelectionConfig,
    incumbent_counts: &HashMap<Component, usize>,
    guard_fn: F,
    evidence: Option<&PairedEvidenceMap>,
) -> PairedRound
where
    F: Fn(f64, Option<f64>) -> Vec<String>,
{
    let mut decisions = Vec::with_capacity(candidates.len());
    let mut reports = Vec::with_capacity(candidates.len());
    let mut adm: Vec<(String, f64)> = Vec::new();
    for (variant, S, C, components) in candidates {
        let guards = if S.is_some() {
            guard_fn(incumbent_S, *S)
        } else {
            Vec::new()
        };
        let cand_evidence = evidence.and_then(|e| e.get(variant));
        let (d, report) = judge_with_evidence(
            variant,
            *S,
            *C,
            incumbent_S,
            incumbent_C,
            components,
            S_star,
            delta,
            cfg,
            incumbent_counts,
            &guards,
            cand_evidence,
        );
        if d.admissible {
            if let Some(s) = d.S {
                adm.push((variant.clone(), s));
            }
        }
        decisions.push(d);
        reports.push(report);
    }
    // argmax by S' (RRSI: stable on the candidate's own S, ties resolved
    // by the order in `candidates` — Rust's `max_by` keeps the first
    // occurrence, which is the natural "earlier variant" tie-break).
    let winner = adm
        .into_iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    (winner.map(|(v, _)| v), decisions, reports)
}

/// Relative cost change `Delta C = (C' - C_t) / C_t`; `0` when either
/// side has no token count (RRSI's `evaluate.relative_cost_change` —
/// duplicated here so the selection module compiles standalone, but
/// algebraically identical to the upstream).
pub fn relative_cost_change(C_cand: Option<f64>, C_inc: Option<f64>) -> f64 {
    match (C_cand, C_inc) {
        (Some(c), Some(i)) if i > 0.0 => (c - i) / i,
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg_with_delta(d: f64) -> SelectionConfig {
        SelectionConfig {
            delta: d,
            ..SelectionConfig::default()
        }
    }

    #[test]
    fn cost_rule_gain_above_delta_uses_l1_budget() {
        // delta_S = 0.02 > delta = 0.005 → L1 budget branch.
        // budget = beta0 + beta1 * delta_S = 0.10 + 40 * 0.02 = 0.90.
        // delta_C = 0.50 <= 0.90 → pass.
        let cfg = cfg_with_delta(0.005);
        let (ok, why) = cost_rule(0.02, 0.50, 0, 0.005, &cfg);
        assert!(ok);
        assert!(why.contains("budget 0.900"));
        assert!(why.contains("delta 0.0050"));
    }

    #[test]
    fn cost_rule_gain_above_delta_rejects_over_budget() {
        // Same budget branch, but delta_C = 1.0 > 0.90 → fail.
        let cfg = cfg_with_delta(0.005);
        let (ok, why) = cost_rule(0.02, 1.0, 0, 0.005, &cfg);
        assert!(!ok);
        assert!(why.contains("> budget"));
    }

    #[test]
    fn cost_rule_gain_at_exactly_delta_uses_shaped_branch() {
        // delta_S == delta → "within band" branch (not strictly greater
        // than). Even at exactly zero novelty and zero cost change,
        // a positive but tiny gain would still go through the shaped
        // branch; the result depends on weights.
        let cfg = cfg_with_delta(0.01);
        let (ok, why) = cost_rule(0.01, 0.0, 0, 0.01, &cfg);
        // shaped = 100*0.01 - 15*0 + 0.5*0 = 1.0 > 0 → ok.
        assert!(ok);
        assert!(why.contains("within delta"));
        assert!(why.contains("shaped"));
    }

    #[test]
    fn cost_rule_gain_below_delta_with_no_novelty_and_no_cost_rejects() {
        // Gain within band, no novelty, no cost change → shaped = 0 →
        // NOT strictly > 0 → reject.
        let cfg = cfg_with_delta(0.01);
        let (ok, why) = cost_rule(0.0, 0.0, 0, 0.01, &cfg);
        assert!(!ok);
        assert!(why.contains("<= 0"));
    }

    #[test]
    fn cost_rule_gain_below_delta_with_novelty_passes() {
        // Same as above but with novelty = 2; shaped = 0 + 0 + 0.5*2 = 1.0 → pass.
        let cfg = cfg_with_delta(0.01);
        let (ok, why) = cost_rule(0.0, 0.0, 2, 0.01, &cfg);
        assert!(ok);
        assert!(why.contains("nu=2"));
    }

    #[test]
    fn cost_rule_cost_increase_within_band_reduces_shaped() {
        // Within band, cost went up by 50%; w_c * delta_C = 15 * 0.5 = 7.5.
        // Gain = +0.01 → w_s * delta_S = 1.0. Shaped = 1.0 - 7.5 + 0 = -6.5 → fail.
        let cfg = cfg_with_delta(0.05);
        let (ok, _why) = cost_rule(0.01, 0.5, 0, 0.05, &cfg);
        assert!(!ok);
    }

    #[test]
    fn judge_unmeasured_candidate_is_inadmissible() {
        // cand.ev is None → not evaluated → Refused without measurement.
        let cfg = cfg_with_delta(0.005);
        let inc_counts = HashMap::new();
        let d = judge(
            "A",
            None,
            None,
            0.9,
            Some(100.0),
            &[],
            0.95,
            0.005,
            &cfg,
            &inc_counts,
            &[],
        );
        assert!(!d.admissible);
        assert_eq!(d.reason, "not evaluated");
    }

    #[test]
    fn judge_below_noise_adjusted_floor_is_inadmissible() {
        // S* = 0.95, delta = 0.005 → floor = 0.945. S' = 0.94 → fail.
        let cfg = cfg_with_delta(0.005);
        let inc_counts = HashMap::new();
        let d = judge(
            "A",
            Some(0.94),
            Some(100.0),
            0.9,
            Some(100.0),
            &[],
            0.95,
            0.005,
            &cfg,
            &inc_counts,
            &[],
        );
        assert!(!d.admissible);
        assert!(d.reason.contains("below noise-adjusted floor"));
    }

    #[test]
    fn judge_at_floor_is_admissible() {
        // S' = floor exactly → 0.945 >= 0.945 → admissible (the rule
        // is "less than the floor" is refused, not "less than or
        // equal"). The cost rule then applies.
        let cfg = cfg_with_delta(0.005);
        let inc_counts = HashMap::new();
        let d = judge(
            "A",
            Some(0.945),
            Some(100.0),
            0.9,
            Some(100.0),
            &[],
            0.95,
            0.005,
            &cfg,
            &inc_counts,
            &[],
        );
        assert!(d.admissible);
    }

    #[test]
    fn judge_above_floor_but_cost_rule_fails_is_inadmissible() {
        // S' = 0.96 → clear of floor. Delta_S = +0.06 → L1 branch.
        // Delta_C = 5.0 → budget = 0.10 + 40*0.06 = 2.5 → fail.
        let cfg = cfg_with_delta(0.005);
        let inc_counts = HashMap::new();
        let d = judge(
            "A",
            Some(0.96),
            Some(500.0),
            0.9,
            Some(100.0),
            &[],
            0.95,
            0.005,
            &cfg,
            &inc_counts,
            &[],
        );
        assert!(!d.admissible);
        assert!(d.reason.contains("cost rule failed"));
    }

    #[test]
    fn judge_above_floor_cost_rule_passes_but_guard_fails_is_inadmissible() {
        // Guards are non-compensatory: they short-circuit the rule.
        let cfg = cfg_with_delta(0.005);
        let inc_counts = HashMap::new();
        let guards = vec!["valid-rate drop > 5%".to_owned()];
        let d = judge(
            "A",
            Some(0.96),
            Some(100.0),
            0.9,
            Some(100.0),
            &[],
            0.95,
            0.005,
            &cfg,
            &inc_counts,
            &guards,
        );
        assert!(!d.admissible);
        assert!(d.reason.contains("domain guard violated"));
        assert_eq!(d.guards, guards);
    }

    #[test]
    fn judge_clean_candidate_is_admissible() {
        let cfg = cfg_with_delta(0.005);
        let inc_counts = HashMap::new();
        let d = judge(
            "A",
            Some(0.96),
            Some(100.0),
            0.9,
            Some(100.0),
            &[],
            0.95,
            0.005,
            &cfg,
            &inc_counts,
            &[],
        );
        assert!(d.admissible);
        assert!(d.reason.contains("admissible"));
    }

    #[test]
    fn judge_novelty_counts_components_never_in_incumbent() {
        // candidate opens skill + memory; incumbent has neither.
        // nu = 2 (both structural and unseen).
        let cfg = cfg_with_delta(0.05);
        let inc_counts = HashMap::new();
        let d = judge(
            "A",
            Some(0.90),
            Some(100.0),
            0.9,
            Some(100.0),
            &[Component::Skill, Component::Memory],
            0.95,
            0.05,
            &cfg,
            &inc_counts,
            &[],
        );
        assert_eq!(d.novelty, 2);
    }

    #[test]
    fn select_round_picks_highest_S_among_admissible() {
        let cfg = cfg_with_delta(0.005);
        let inc_counts = HashMap::new();
        let cands = vec![
            (
                "A".to_owned(),
                Some(0.94_f64),
                Some(100.0),
                vec![Component::Skill],
            ),
            (
                "B".to_owned(),
                Some(0.97_f64),
                Some(100.0),
                vec![Component::Skill],
            ),
            (
                "C".to_owned(),
                Some(0.96_f64),
                Some(100.0),
                vec![Component::Skill],
            ),
        ];
        let (winner, decisions) = select_round(
            &cands,
            0.9,
            Some(100.0),
            0.95,
            0.005,
            &cfg,
            &inc_counts,
            |_, _| Vec::new(),
        );
        assert_eq!(winner.as_deref(), Some("B"));
        assert_eq!(decisions.len(), 3);
        assert!(decisions[1].admissible);
    }

    #[test]
    fn select_round_returns_none_when_no_candidate_admissible() {
        let cfg = cfg_with_delta(0.005);
        let inc_counts = HashMap::new();
        // Both candidates fail the noise-adjusted floor.
        let cands = vec![
            (
                "A".to_owned(),
                Some(0.80_f64),
                Some(100.0),
                vec![Component::Skill],
            ),
            (
                "B".to_owned(),
                Some(0.85_f64),
                Some(100.0),
                vec![Component::Skill],
            ),
        ];
        let (winner, _decisions) = select_round(
            &cands,
            0.9,
            Some(100.0),
            0.95,
            0.005,
            &cfg,
            &inc_counts,
            |_, _| Vec::new(),
        );
        assert_eq!(winner, None);
    }

    #[test]
    fn select_round_skips_unmeasured_candidates() {
        // A is None (not evaluated); B is admissible.
        let cfg = cfg_with_delta(0.005);
        let inc_counts = HashMap::new();
        let cands = vec![
            ("A".to_owned(), None, None, vec![Component::Skill]),
            (
                "B".to_owned(),
                Some(0.97_f64),
                Some(100.0),
                vec![Component::Skill],
            ),
        ];
        let (winner, decisions) = select_round(
            &cands,
            0.9,
            Some(100.0),
            0.95,
            0.005,
            &cfg,
            &inc_counts,
            |_, _| Vec::new(),
        );
        assert_eq!(winner.as_deref(), Some("B"));
        assert!(!decisions[0].admissible);
        assert!(decisions[1].admissible);
    }

    #[test]
    fn relative_cost_change_normal_formula() {
        assert!((relative_cost_change(Some(110.0), Some(100.0)) - 0.10).abs() < 1e-9);
        assert!((relative_cost_change(Some(90.0), Some(100.0)) - (-0.10)).abs() < 1e-9);
        assert_eq!(relative_cost_change(Some(100.0), Some(0.0)), 0.0);
        assert_eq!(relative_cost_change(None, Some(100.0)), 0.0);
        assert_eq!(relative_cost_change(Some(100.0), None), 0.0);
    }

    #[test]
    fn selection_config_default_matches_rrsi_paper() {
        // The RRSI paper / config.py defaults; a regression here means
        // the port drifted.
        let cfg = SelectionConfig::default();
        assert_eq!(cfg.delta, 0.005);
        assert_eq!(cfg.beta0, 0.10);
        assert_eq!(cfg.beta1, 40.0);
        assert_eq!(cfg.w_s, 100.0);
        assert_eq!(cfg.w_c, 15.0);
        assert_eq!(cfg.w_n, 0.5);
    }

    #[test]
    fn decision_carries_every_facet_for_post_hoc_audit() {
        // The decision is the audit trail: S, C, delta_S, delta_C,
        // novelty, guards, reason. Verify the field set is complete.
        let d = Decision {
            variant: "A".to_owned(),
            admissible: true,
            reason: "ok".to_owned(),
            S: Some(0.9),
            C: Some(100.0),
            delta_S: Some(0.01),
            delta_C: Some(0.0),
            novelty: 1,
            guards: vec![],
        };
        assert_eq!(d.variant, "A");
        assert!(d.admissible);
        assert_eq!(d.S, Some(0.9));
        assert_eq!(d.delta_S, Some(0.01));
        assert_eq!(d.novelty, 1);
    }

    // ---- M4 / M10: the paired gate and the resolution guard ----

    fn counts(repairs: &[&str], regressions: &[&str]) -> PairedCounts {
        let repairs: Vec<String> = repairs.iter().map(|s| (*s).to_owned()).collect();
        let regressions: Vec<String> = regressions.iter().map(|s| (*s).to_owned()).collect();
        PairedCounts {
            net_gain: repairs.len() as isize - regressions.len() as isize,
            repairs,
            regressions,
            ..PairedCounts::default()
        }
    }

    #[test]
    fn paired_gate_refuses_when_there_are_no_stable_transitions() {
        // f + b = 0: z is undefined, so the gate refuses rather than
        // dividing by zero (and never accepts on fragile-only flips).
        let gate = PairedGate {
            min_net: 0,
            min_z: 0.0,
        };
        let r = gate.evaluate(0, 0, None);
        assert!(!r.passed);
        assert_eq!(r.z, 0.0);
        assert!(r.reason.contains("no stable transitions"));
    }

    #[test]
    fn paired_gate_refuses_below_min_net() {
        // f = 1, b = 1 -> net 0 < min_net 1 (z is 0 too).
        let gate = PairedGate {
            min_net: 1,
            min_z: 0.0,
        };
        let r = gate.evaluate(1, 1, None);
        assert!(!r.passed);
        assert_eq!(r.net, 0);
        assert!(r.reason.contains("net 0 < min_net 1"));
    }

    #[test]
    fn paired_gate_refuses_below_min_z() {
        // f = 2, b = 1 -> net 1 (passes min_net) but z = 1/sqrt(3) ~ 0.577.
        let gate = PairedGate {
            min_net: 1,
            min_z: 1.0,
        };
        let r = gate.evaluate(2, 1, None);
        assert!(!r.passed);
        assert_eq!(r.net, 1);
        assert!((r.z - 1.0 / 3.0_f64.sqrt()).abs() < 1e-12);
        assert!(r.reason.contains("z 0.5774 < min_z 1"));
    }

    #[test]
    fn paired_gate_accepts_when_net_and_z_clear() {
        // f = 4, b = 1 -> net 3 >= 1 and z = 3/sqrt(5) ~ 1.342 >= 1.
        let gate = PairedGate {
            min_net: 1,
            min_z: 1.0,
        };
        let r = gate.evaluate(4, 1, Some(0.05));
        assert!(r.passed);
        assert_eq!(r.net, 3);
        assert_eq!(r.resolution_2sigma, Some(0.05));
        assert!(r.reason.contains("paired gate passed"));
    }

    #[test]
    fn resolution_report_matches_the_sample_size_formula() {
        // n = 154, rho = 0.10 -> sigma = sqrt(0.10/154) ~ 0.02548,
        // 2 sigma ~ 0.05096; for delta = 0.05, min_n = ceil(4*0.10/0.0025) = 160.
        let r = ResolutionReport::compute(154, 0.10, 0.05);
        assert!((r.sigma - (0.10_f64 / 154.0).sqrt()).abs() < 1e-12);
        assert!((r.resolution_2sigma - 2.0 * r.sigma).abs() < 1e-12);
        assert_eq!(r.min_n, 160);
        assert!(!r.resolved());
        // The same split with more questions resolves it.
        assert!(ResolutionReport::compute(160, 0.10, 0.05).resolved());
        // A zero effect size is never resolvable, and an empty split has
        // an infinite band rather than a panic.
        assert_eq!(ResolutionReport::compute(10, 0.1, 0.0).min_n, usize::MAX);
        assert!(ResolutionReport::compute(0, 0.1, 0.05)
            .resolution_2sigma
            .is_infinite());
    }

    fn cands() -> Vec<CandidateMeasurement> {
        vec![
            (
                "fragile-gain".to_owned(),
                Some(0.96_f64),
                Some(100.0),
                vec![Component::Skill],
            ),
            (
                "stable-gain".to_owned(),
                Some(0.95_f64),
                Some(100.0),
                vec![Component::Skill],
            ),
        ]
    }

    #[test]
    fn default_config_accepts_a_fragile_only_gain() {
        // The single-evaluation path has no paired evidence at all: the
        // fragile candidate's higher S' wins the argmax.
        let cfg = cfg_with_delta(0.005);
        assert!(cfg.paired_gate.is_none());
        assert!(cfg.min_resolution_n.is_none());
        let (winner, decisions) = select_round(
            &cands(),
            0.90,
            Some(100.0),
            0.90,
            0.005,
            &cfg,
            &HashMap::new(),
            |_, _| Vec::new(),
        );
        assert_eq!(winner.as_deref(), Some("fragile-gain"));
        assert!(decisions.iter().all(|d| d.admissible));
    }

    #[test]
    fn paired_gate_refuses_a_fragile_only_gain_before_argmax() {
        // Same candidates, same scores, but the paired evidence says the
        // fragile candidate has zero stable transitions. The gate turns
        // it inadmissible before the argmax, so the stable candidate wins.
        let cfg = SelectionConfig {
            delta: 0.005,
            paired_gate: Some(PairedGate {
                min_net: 1,
                min_z: 1.0,
            }),
            ..SelectionConfig::default()
        };
        let mut evidence = HashMap::new();
        evidence.insert(
            "fragile-gain".to_owned(),
            PairedEvidence::from_counts(counts(&[], &[])),
        );
        evidence.insert(
            "stable-gain".to_owned(),
            PairedEvidence::from_counts(counts(&["q1", "q2"], &[])),
        );
        let (winner, decisions, reports) = select_round_with_evidence(
            &cands(),
            0.90,
            Some(100.0),
            0.90,
            0.005,
            &cfg,
            &HashMap::new(),
            |_, _| Vec::new(),
            Some(&evidence),
        );
        assert_eq!(winner.as_deref(), Some("stable-gain"));
        assert!(!decisions[0].admissible);
        assert!(decisions[0].reason.contains("no stable transitions"));
        assert!(decisions[1].admissible);
        assert_eq!(reports[0].as_ref().map(|r| r.passed), Some(false));
        assert_eq!(reports[1].as_ref().map(|r| r.passed), Some(true));
    }

    #[test]
    fn paired_gate_without_evidence_fails_toward_refusal() {
        let cfg = SelectionConfig {
            delta: 0.005,
            paired_gate: Some(PairedGate {
                min_net: 1,
                min_z: 1.0,
            }),
            ..SelectionConfig::default()
        };
        let d = judge(
            "A",
            Some(0.96),
            Some(100.0),
            0.90,
            Some(100.0),
            &[Component::Skill],
            0.90,
            0.005,
            &cfg,
            &HashMap::new(),
            &[],
        );
        assert!(d.admissible, "the base rule alone accepts it");
        let (d, report) = judge_with_evidence(
            "A",
            Some(0.96),
            Some(100.0),
            0.90,
            Some(100.0),
            &[Component::Skill],
            0.90,
            0.005,
            &cfg,
            &HashMap::new(),
            &[],
            None,
        );
        assert!(!d.admissible);
        assert!(d.reason.contains("no paired evidence"));
        assert!(report.is_none());
    }

    #[test]
    fn resolution_guard_refuses_a_gain_inside_the_band() {
        // 154 questions, rho 0.10 -> 2 sigma ~ 0.051. A +0.01 gain is
        // inside the band, and the split is below the 160-question
        // minimum, so the step is refused as unresolved.
        let cfg = SelectionConfig {
            delta: 0.005,
            min_resolution_n: Some(160),
            ..SelectionConfig::default()
        };
        let evidence = PairedEvidence::from_counts(counts(&["q1"], &[]))
            .with_resolution(ResolutionReport::compute(154, 0.10, 0.05));
        let (d, _report) = judge_with_evidence(
            "A",
            Some(0.91),
            Some(100.0),
            0.90,
            Some(100.0),
            &[Component::Skill],
            0.90,
            0.005,
            &cfg,
            &HashMap::new(),
            &[],
            Some(&evidence),
        );
        assert!(!d.admissible);
        assert!(d.reason.contains("below development-set resolution"));
        assert!(d.reason.contains("N 154 < N_min 160"));

        // A gain outside the band is evidence even on a small split.
        let (d, _report) = judge_with_evidence(
            "A",
            Some(0.97),
            Some(100.0),
            0.90,
            Some(100.0),
            &[Component::Skill],
            0.90,
            0.005,
            &cfg,
            &HashMap::new(),
            &[],
            Some(&evidence),
        );
        assert!(d.admissible);
    }
}

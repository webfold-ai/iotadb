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
        }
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
pub fn select_round<F>(
    candidates: &[(String, Option<f64>, Option<f64>, Vec<Component>)],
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
    let mut decisions = Vec::with_capacity(candidates.len());
    let mut adm: Vec<(String, f64)> = Vec::new();
    for (variant, S, C, components) in candidates {
        let guards = if S.is_some() {
            guard_fn(incumbent_S, *S)
        } else {
            Vec::new()
        };
        let d = judge(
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
        );
        if d.admissible {
            if let Some(s) = d.S {
                adm.push((variant.clone(), s));
            }
        }
        decisions.push(d);
    }
    // argmax by S' (RRSI: stable on the candidate's own S, ties resolved
    // by the order in `candidates` — Rust's `max_by` keeps the first
    // occurrence, which is the natural "earlier variant" tie-break).
    let winner = adm
        .into_iter()
        .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    (winner.map(|(v, _)| v), decisions)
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
}

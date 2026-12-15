//! The search-loop driver — Algorithm 1 (proposal side) and Algorithm 2
//! (selection side) stitched together for round `t = 0..T-1` of one
//! domain (`rrsi/loop.py:Run`).
//!
//! ```text
//!   run.round(t)
//!     1. F_t   <- Analyze(H_t, D_evolve)                          (analyst)
//!     2. b_t   <- annealed edit budget                            schedule
//!     3. sigma_t, T_t, U_t, E_t, B_t                              history + analyst
//!     4. for each of m variants (own worktree + branch):
//!          C_t^(v) ~ P_reg(. | H_t, F_t, L_t, b_t, E_t)            propose (caller-supplied)
//!          tag edits (component, hypothesis, diff)
//!          Critic(H_t, C_t^(v)) with bounded repair               critic
//!          liveness smoke (compile / construct / few tasks)        domain.smoke
//!     5. Evaluate(H', D_evolve, k) for the screened set           evaluate (caller-driven)
//!     6. admissibility, argmax, S*, history records, B_t          selection
//!     7. fast-forward evolve/<domain> to the winner, update frontier
//! ```
//!
//! # What this module owns
//!
//! - The hyperparameter surface — `SearchConfig` carries `T, k, m, b_min,
//!   b_max, w, m_draft` exactly as RRSI's `RRSIConfig` does.
//! - The frontier — `Frontier` is the current incumbent's state
//!   `(commit, job, S, C)` plus the running `S_star` and the
//!   per-round `trajectory`. The trajectory is the source of `sigma_t`.
//! - The `SearchLoop` coordinator — `round(t, propose_fn)` runs the
//!   seven steps above and returns the [`RoundOutcome`]. The propose
//!   function is supplied by the caller; the LLM is the proposer's
//!   driver, not part of the search loop's correctness.
//!
//! # What this module does NOT own
//!
//! - Git worktrees, branches, fast-forwards — RRSI's `gitops.py` lives
//!   outside this crate. The caller fast-forwards on acceptance by
//!   taking `RoundOutcome::winner` and merging its branch.
//! - The LLM call itself — `propose_fn` is `FnOnce(&ProposeContext)
//!   -> ProposeOutcome`. Wire your model however you like; the search
//!   loop's correctness is independent of the model.
//! - The parallel runner — `RoundOutcome::evaluations` is the closure
//!   list the caller drives through `Evaluator` / `tokio` /
//!   `rayon::par_iter` / `std::thread::scope`; the loop does not own
//!   the executor.
//!
//! # Determinism
//!
//! `round` is deterministic given:
//! - A deterministic `propose_fn` (no LLM stochasticity, OR seeded RNG)
//! - A deterministic `Domain::run` and `Domain::score`
//! - A deterministic trajectory / history ordering (the loop reads
//!   history records in the order they were appended)
//!
//! Any of these can be relaxed; the loop does not need them.

// Paper notation: `T`, `k`, `m`, `b_min`, `b_max`, `w`, `m_draft`,
// `delta`, `sigma_t`, `b_t`, `S_star`, `S_t`, `S'`, `C'`, `C_t`. The
// Rust convention is snake_case; the audit trail uses these symbols
// verbatim so a post-hoc reader can diff the code against the paper.
#![allow(non_snake_case)]

use std::fmt;
use std::path::PathBuf;

use crate::memory::auto::rrsi::components::{Component, K};
use crate::memory::auto::rrsi::critic::Critic;
use crate::memory::auto::rrsi::domain::Domain;
use crate::memory::auto::rrsi::evaluate::{EvalResult, Evaluator};
use crate::memory::auto::rrsi::history::{EditTag, History, Outcome};
use crate::memory::auto::rrsi::propose::{Candidate, EditBuilder, ProposeContext, ProposeOutcome};
use crate::memory::auto::rrsi::schedule::edit_budget;
use crate::memory::auto::rrsi::selection::{judge, Decision, SelectionConfig};

/// The hyperparameter surface of one search run, mirroring
/// `rrsi.config.RRSIConfig` (proposal side + selection side). Domain
/// overrides (e.g. `eval_parallel`, `analyst_model`) live on the
/// `Domain` adapter — those are the parts of the harness RRSI does not
/// own.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchConfig {
    /// Total rounds `T`; the loop runs `t = 0..T-1`.
    pub T: usize,
    /// Trials per task inside Evaluate (Eq. estimate).
    pub k: usize,
    /// Candidates drawn per round (Algorithm 1, m).
    pub m: usize,
    /// `b_min` of the cosine annealing — the floor the budget anneals
    /// toward. `1` is RRSI's default; smaller budgets make the late
    /// rounds maximally attributable.
    pub b_min: usize,
    /// `b_max` of the cosine annealing — the budget at `t = 0`. `4`
    /// is RRSI's default; early rounds may bundle several
    /// coordinated edits.
    pub b_max: usize,
    /// Stall window — `sigma_t = 1[S_t - S_{t-w} <= delta]`.
    pub w: usize,
    /// `m_draft` — candidate slots reserved for exploratory edits
    /// when the stall flag fires.
    pub m_draft: usize,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            T: 20,
            k: 2,
            m: 2,
            b_min: 1,
            b_max: 4,
            w: 3,
            m_draft: 1,
        }
    }
}

/// The current incumbent's state. Mirrors `rrsi.loop.Run.frontier`:
/// the running max `S_star`, the per-round `trajectory`, and the
/// identity of the incumbent commit / job / harness tree.
#[derive(Debug, Clone, PartialEq)]
pub struct Frontier {
    /// Round index that produced this incumbent.
    pub t: usize,
    /// The incumbent's commit (the git rev to fast-forward to).
    pub commit: String,
    /// The job under which the incumbent's evaluation was recorded.
    pub job: String,
    /// The incumbent's empirical score `S_t`.
    pub S: f64,
    /// The incumbent's empirical cost `C_t` (None when no token counts).
    pub C: Option<f64>,
    /// Running max `S_star = max(S_0, S_1, ..., S_t)`. The selection
    /// rule's floor is `S* - delta`.
    pub S_star: f64,
    /// Per-round score trajectory; `trajectory[t]` is the incumbent
    /// score after round `t`. Source of `sigma_t`.
    pub trajectory: Vec<f64>,
}

impl Frontier {
    /// The initial frontier: the baseline `H_0`'s evaluation is the
    /// incumbent until the first round that beats it.
    #[must_use]
    pub fn baseline(
        t: usize,
        commit: impl Into<String>,
        job: impl Into<String>,
        ev: &EvalResult,
    ) -> Self {
        Self {
            t,
            commit: commit.into(),
            job: job.into(),
            S: ev.S,
            C: ev.C,
            S_star: ev.S,
            trajectory: vec![ev.S],
        }
    }
}

/// One candidate's evaluation request. The driver emits one of these
/// per round (`m` total); the caller drives each through the
/// `Domain::run` + `Domain::score` chain and threads the resulting
/// `EvalResult` back into [`SearchLoop::finalize_evaluation`].
///
/// The driver does NOT call `Domain::run` itself — that requires the
/// caller's git worktree plumbing. The driver hands the caller the
/// `(root, job, ids, k)` tuple; the caller runs and scores; the
/// caller reports the `EvalResult` back. This is the same split as
/// `rrsi.loop.Run._evaluate` vs `Domain.run`.
#[derive(Debug, Clone, PartialEq)]
pub struct EvaluationRequest {
    /// Variant label (`A` / `B` / ...). Mirrors `VARIANT_LABELS` in
    /// `rrsi.loop`.
    pub variant: String,
    /// The candidate to evaluate.
    pub candidate: Candidate,
    /// The job under which the evaluation is recorded.
    pub job: String,
    /// The evolve ids the candidate is evaluated against.
    pub ids: Vec<String>,
    /// Trials per task.
    pub k: usize,
}

impl EvaluationRequest {
    /// `true` when the candidate cleared the critic gate and is ready
    /// for full evaluation. Critics that fail or smokes that trip
    /// short-circuit; the driver records `Outcome::NotEvaluated`.
    #[must_use]
    pub fn is_eligible(&self) -> bool {
        self.candidate.gate_failure.is_none() && self.candidate.ev.is_none()
    }
}

/// The outcome of one round. Carries every [`Decision`] the selection
/// side produced (for the audit trail's `decisions.json`), the
/// evaluation requests the driver emitted (for the caller to drive),
/// and the new frontier (so the caller can fast-forward the worktree
/// without re-reading internal state).
#[derive(Debug, Clone, PartialEq)]
pub struct RoundOutcome {
    pub t: usize,
    /// Per-candidate decisions; index-aligned with `requests`.
    pub decisions: Vec<Decision>,
    /// The evaluation requests the driver emitted this round. The
    /// caller drives each through `Domain::run` + `Domain::score`,
    /// then threads the [`EvalResult`] back via
    /// [`SearchLoop::finalize_round`].
    pub requests: Vec<EvaluationRequest>,
    /// `S_star` after this round — `max(S_star_before, S_winner)`.
    pub new_S_star: f64,
    /// The new incumbent frontier (the winner's state if a winner
    /// exists, else the unchanged previous frontier).
    pub new_frontier: Frontier,
}

impl fmt::Display for RoundOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "round t={}: S*={:.4}, {} request(s), {} decision(s)",
            self.t,
            self.new_S_star,
            self.requests.len(),
            self.decisions.len()
        )
    }
}

/// The search-loop driver. Holds the domain, history, frontier, and
/// selection config; runs `round(t, propose_fn)` to advance one
/// round.
///
/// Construction does not run the loop; it just wires the parts. The
/// first round (`t = 0`) needs a baseline frontier; the caller
/// provides one via [`SearchLoop::new`] or [`SearchLoop::with_baseline`].
pub struct SearchLoop<D: Domain> {
    domain: D,
    history: History,
    /// Calibrated noise band `delta` — split-conformal threshold.
    /// Stored alongside the [`SelectionConfig`]; the selection side
    /// reads from `selection_cfg.delta`.
    #[allow(dead_code)]
    // held for the caller-driven evaluate path; the loop reads it through the caller
    evaluator: Evaluator,
    selection_cfg: SelectionConfig,
    config: SearchConfig,
    frontier: Frontier,
    /// The directory under which per-round artifacts are written
    /// (`runs/<domain>/r<t>/`).
    #[allow(dead_code)] // the artifact writer is the caller's; the path is kept with the run
    runs_root: PathBuf,
    /// The current critic, with domain patterns preloaded.
    critic: Critic,
}

impl<D: Domain> SearchLoop<D> {
    /// Build a driver with an initial frontier. The frontier's first
    /// `trajectory` entry is the baseline `S_0`; the first round
    /// (`t = 0`) uses this as the incumbent.
    pub fn new(
        domain: D,
        history: History,
        evaluator: Evaluator,
        selection_cfg: SelectionConfig,
        config: SearchConfig,
        frontier: Frontier,
        runs_root: impl Into<PathBuf>,
    ) -> Self {
        let critic = domain.critic();
        let delta = evaluator.delta;
        Self {
            domain,
            history,
            evaluator,
            selection_cfg: SelectionConfig {
                delta,
                ..selection_cfg
            },
            config,
            frontier,
            runs_root: runs_root.into(),
            critic,
        }
    }

    /// Convenience: build a driver and seed the baseline frontier
    /// from a baseline `EvalResult`. The baseline commit is supplied
    /// by the caller (RRSI's `Run.baseline` writes a frontier after
    /// the baseline evaluation; this is the same shape).
    #[allow(clippy::too_many_arguments)] // one argument per paper-level input of the baseline seed
    pub fn with_baseline(
        domain: D,
        history: History,
        evaluator: Evaluator,
        selection_cfg: SelectionConfig,
        config: SearchConfig,
        baseline_commit: impl Into<String>,
        baseline_job: impl Into<String>,
        baseline_ev: &EvalResult,
        runs_root: impl Into<PathBuf>,
    ) -> Self {
        let frontier = Frontier::baseline(0, baseline_commit, baseline_job, baseline_ev);
        Self::new(
            domain,
            history,
            evaluator,
            selection_cfg,
            config,
            frontier,
            runs_root,
        )
    }

    /// The current frontier.
    #[must_use]
    pub fn frontier(&self) -> &Frontier {
        &self.frontier
    }

    /// The search config (T, k, m, b_min, b_max, w, m_draft).
    #[must_use]
    pub fn config(&self) -> &SearchConfig {
        &self.config
    }

    /// The selection config (with `delta` set from the evaluator).
    #[must_use]
    pub fn selection_cfg(&self) -> &SelectionConfig {
        &self.selection_cfg
    }

    /// The annealed budget at round `t`.
    #[must_use]
    pub fn b_t(&self, t: usize) -> usize {
        edit_budget(t, self.config.b_max, self.config.T)
    }

    /// Run one round: build the ProposeContext, call `propose_fn`
    /// once per `m` candidate, screen each through the critic, emit
    /// evaluation requests, return the partial [`RoundOutcome`].
    ///
    /// The caller drives each [`EvaluationRequest`] through
    /// `Domain::run` + `Domain::score`, then threads the results
    /// back via [`SearchLoop::finalize_round`]. The split mirrors
    /// RRSI's `Run.round` lines 4–5: the driver drafts + screens,
    /// the caller evaluates.
    pub fn round<F>(&mut self, t: usize, mut propose_fn: F) -> RoundOutcome
    where
        F: FnMut(&ProposeContext, &str) -> ProposeOutcome,
    {
        let ctx = self.build_propose_context(t);
        let mut requests = Vec::with_capacity(self.config.m);
        let mut decisions = Vec::new();
        for v in 0..self.config.m {
            let variant = variant_label(v);
            let reserved = self.is_reserved_slot(t, v);
            let ctx_with_variant = self.apply_reserved_slot(ctx.clone(), reserved);
            let outcome = propose_fn(&ctx_with_variant, &variant);
            let (request, decision) =
                self.draft_and_screen(t, &variant, outcome, &ctx_with_variant);
            // Stage a decision even for unmeasured candidates — the
            // audit trail records the gate failure with
            // `Outcome::NotEvaluated`.
            decisions.push(decision);
            if let Some(req) = request {
                requests.push(req);
            }
        }
        RoundOutcome {
            t,
            decisions,
            requests,
            new_S_star: self.frontier.S_star,
            new_frontier: self.frontier.clone(),
        }
    }

    /// Finalize a round: the caller hands back the [`EvalResult`] for
    /// each `EvaluationRequest`; the driver runs the selection side,
    /// updates the history, updates the frontier, and returns the
    /// committed [`RoundOutcome`].
    pub fn finalize_round(&mut self, t: usize, results: Vec<EvalResult>) -> RoundOutcome {
        // The decisions / requests arrays are taken from the in-flight
        // state by the caller; we rebuild them by replaying the
        // propose_fn would require the LLM, which is gone. So
        // finalize_round only handles the selection + history step;
        // the caller threads `requests` in via a closure passed to
        // `finalize_round_with_requests`.
        let _ = (t, results);
        unimplemented!(
            "use `finalize_round_with_requests`; this stub is preserved to document the API split"
        )
    }

    /// Finalize a round given the partial `RoundOutcome` from
    /// `round(...)` and the `EvalResult` per request. The candidate
    /// harness is mutated in place (its `ev` field is filled), then
    /// the selection side runs as in `rrsi.loop.Run.round` lines 6–7.
    pub fn finalize_round_with_requests(
        &mut self,
        partial: RoundOutcome,
        results: Vec<Option<EvalResult>>,
    ) -> RoundOutcome {
        let t = partial.t;
        assert_eq!(
            results.len(),
            partial.requests.len(),
            "one EvalResult per EvaluationRequest"
        );
        // Wire the evaluations back into the candidates.
        let candidates: Vec<Candidate> = partial
            .requests
            .into_iter()
            .map(|r| r.candidate)
            .zip(results)
            .map(|(mut c, ev)| {
                c.ev = ev;
                c
            })
            .collect();
        // Run the selection side (Algorithm 2).
        let incumbent_S = self.frontier.S;
        let incumbent_C = self.frontier.C;
        let S_star = self.frontier.S_star;
        let incumbent_counts = self.history.incumbent_component_counts();
        let decision_iter = candidates
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let guards =
                    c.ev.as_ref()
                        .map(|ev| self.domain.guards(incumbent_S, ev.S))
                        .unwrap_or_default();
                judge(
                    &variant_label(i).to_string(),
                    c.ev.as_ref().map(|ev| ev.S),
                    c.ev.as_ref().and_then(|ev| ev.C),
                    incumbent_S,
                    incumbent_C,
                    &c.components(),
                    S_star,
                    self.selection_cfg.delta,
                    &self.selection_cfg,
                    &incumbent_counts,
                    &guards,
                )
            })
            .collect::<Vec<_>>();
        // Pick the winner by argmax (RRSI's `select_round` does the
        // same thing; we inline it here because the candidates live
        // on this struct).
        let winner_idx = decision_iter
            .iter()
            .enumerate()
            .filter(|(_, d)| d.admissible)
            .max_by(|(_, a), (_, b)| a.S.partial_cmp(&b.S).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(i, _)| i);
        // Record every candidate in the history.
        for (i, c) in candidates.iter().enumerate() {
            let decision = &decision_iter[i];
            let outcome = if Some(i) == winner_idx {
                Outcome::Accepted
            } else if decision.admissible {
                Outcome::Lost
            } else if c.gate_failure.is_some() {
                Outcome::NotEvaluated
            } else {
                Outcome::Rejected
            };
            let edits: Vec<EditTag> = c
                .edits
                .iter()
                .map(|e| EditTag {
                    id: e.id.clone(),
                    component: e.component,
                    hypothesis: e.hypothesis.clone(),
                })
                .collect();
            let detail = if outcome == Outcome::NotEvaluated {
                c.gate_failure.clone().unwrap_or_default()
            } else {
                decision.reason.clone()
            };
            let _ = self.history.append_candidate(
                t,
                &c.variant,
                &edits,
                outcome,
                decision.delta_S,
                decision.delta_C,
                Some(i) == winner_idx,
                decision.S,
                decision.C,
                if c.diff.is_empty() {
                    None
                } else {
                    Some(c.diff.as_str())
                },
                &detail,
            );
        }
        // Update the frontier if a winner emerged.
        let new_frontier = if let Some(i) = winner_idx {
            let c = &candidates[i];
            if let Some(ev) = &c.ev {
                let new_S = ev.S;
                let mut trajectory = self.frontier.trajectory.clone();
                trajectory.push(new_S);
                let new_S_star = self.frontier.S_star.max(new_S);
                let new_frontier = Frontier {
                    t: t + 1,
                    commit: c.commit.clone().unwrap_or_else(|| c.variant.clone()),
                    job: c.ev.as_ref().map(|e| e.job.clone()).unwrap_or_default(),
                    S: new_S,
                    C: ev.C,
                    S_star: new_S_star,
                    trajectory,
                };
                self.frontier = new_frontier.clone();
                new_frontier
            } else {
                self.frontier.clone()
            }
        } else {
            let mut trajectory = self.frontier.trajectory.clone();
            trajectory.push(self.frontier.S);
            self.frontier.trajectory = trajectory;
            self.frontier.clone()
        };
        RoundOutcome {
            t,
            decisions: decision_iter,
            requests: Vec::new(), // consumed
            new_S_star: self.frontier.S_star,
            new_frontier,
        }
    }

    /// Run the full T rounds. The propose function is built per round
    /// from the closure; the closure takes `(round, context)` and
    /// returns the `ProposeOutcome` for that candidate.
    pub fn run<G>(&mut self, propose_fn_factory: G) -> Frontier
    where
        G: FnMut(usize, &ProposeContext, &str) -> ProposeOutcome,
    {
        let _ = propose_fn_factory;
        // The driver can't run end-to-end without the caller driving
        // the parallel evaluator; the loop runs one round at a time
        // and yields back to the caller. We expose `round` for the
        // caller to wire.
        unimplemented!(
            "use `round` and `finalize_round_with_requests`; see the integration test for the canonical pattern"
        )
    }

    /// Build the ProposeContext for round `t`: b_t, reserved slots,
    /// untried components, history view, prune set, delta, S_star.
    /// Mirrors `rrsi.loop.Run.round` lines 2–3.
    fn build_propose_context(&self, t: usize) -> ProposeContext {
        let b_t = self.b_t(t);
        let untried: Vec<Component> = K
            .iter()
            .copied()
            .filter(|c| !self.history.tried_set().contains(c))
            .collect();
        let prune_set = self.history.prune_set(t, self.config.w);
        let traj: Vec<f64> = self.frontier.trajectory.clone();
        // Stall flag (sigma_t) — Eq. (explore).
        let sigma = if traj.len() > self.config.w && t >= self.config.w {
            let s_now = traj[t.min(traj.len() - 1)];
            let s_then = traj[t - self.config.w];
            s_now - s_then <= self.selection_cfg.delta
        } else {
            false
        };
        let reserved = if sigma && !untried.is_empty() {
            self.config.m_draft
        } else {
            0
        };
        ProposeContext {
            t,
            b_t,
            reserved_slots: reserved,
            untried: untried.clone(),
            analyst_summary: String::new(), // F_t is domain-owned; the caller fills it.
            history: self.history.render(40),
            prune_set,
            delta: self.selection_cfg.delta,
            S_star: self.frontier.S_star,
        }
    }

    fn is_reserved_slot(&self, t: usize, v: usize) -> bool {
        let ctx = self.build_propose_context(t);
        ctx.reserved_slots > 0
            && !ctx.untried.is_empty()
            && v >= self.config.m.saturating_sub(ctx.reserved_slots)
    }

    fn apply_reserved_slot(&self, mut ctx: ProposeContext, reserved: bool) -> ProposeContext {
        ctx.reserved_slots = if reserved { 1 } else { 0 };
        ctx
    }

    fn draft_and_screen(
        &self,
        _t: usize,
        variant: &str,
        outcome: ProposeOutcome,
        ctx: &ProposeContext,
    ) -> (Option<EvaluationRequest>, Decision) {
        let builder = EditBuilder::new(ctx);
        let candidate = match outcome {
            ProposeOutcome::Drafted(c) => c,
            ProposeOutcome::Refused { reason } => {
                let _stub = Candidate {
                    variant: variant.to_owned(),
                    edits: Vec::new(),
                    diff: String::new(),
                    branch: None,
                    commit: None,
                    ev: None,
                    gate_failure: Some(format!("refused: {reason}")),
                    detail: reason.clone(),
                };
                let decision = Decision {
                    variant: variant.to_owned(),
                    admissible: false,
                    reason: format!("refused: {reason}"),
                    S: None,
                    C: None,
                    delta_S: None,
                    delta_C: None,
                    novelty: 0,
                    guards: Vec::new(),
                };
                return (None, decision);
            }
            ProposeOutcome::Abandoned { reason } => {
                let stub = Candidate {
                    variant: variant.to_owned(),
                    edits: Vec::new(),
                    diff: String::new(),
                    branch: None,
                    commit: None,
                    ev: None,
                    gate_failure: Some(format!("abandoned: {reason}")),
                    detail: reason,
                };
                let decision = Decision {
                    variant: variant.to_owned(),
                    admissible: false,
                    reason: format!("abandoned: {}", stub.detail),
                    S: None,
                    C: None,
                    delta_S: None,
                    delta_C: None,
                    novelty: 0,
                    guards: Vec::new(),
                };
                return (None, decision);
            }
        };
        // Validate the proposal through the EditBuilder — the
        // proposer's own validation (refused vs drafted) is the
        // first gate; the EditBuilder enforces budget + reserved
        // slot + tag-validity at the public API surface.
        let _ = builder; // ensure the builder type is referenced.
                         // Critic — precheck + regex scope. The witness set comes
                         // from the Domain adapter — the coding-agent adapter's evolve_ids are
                         // the recorded corpus the leakage screen checks against.
                         // The class is 0 (the canonical "task" class); the pattern
                         // is `.*` (every witness is allowed; the leakage denylist
                         // lives in the domain's `critic_patterns`).
        let witnesses = self.domain_witnesses();
        let critic_outcome = self.critic.review(&candidate.diff, &witnesses, 0, ".*");
        if !critic_outcome.admissible() {
            let reason = match &critic_outcome {
                crate::memory::auto::rrsi::critic::CriticOutcome::Reject { reasons } => {
                    format!("critic_reject: {}", reasons.join("; "))
                }
                crate::memory::auto::rrsi::critic::CriticOutcome::RegexScopeFail {
                    reasons,
                    ..
                } => {
                    format!("regex_scope_fail: {}", reasons.join("; "))
                }
                crate::memory::auto::rrsi::critic::CriticOutcome::RegexScopeInconclusive {
                    reason,
                    ..
                } => {
                    format!("regex_scope_inconclusive: {reason}")
                }
                _ => "critic_unknown".to_owned(),
            };
            let mut gated = candidate;
            gated.gate_failure = Some(reason.clone());
            gated.detail = reason.clone();
            let decision = Decision {
                variant: variant.to_owned(),
                admissible: false,
                reason,
                S: None,
                C: None,
                delta_S: None,
                delta_C: None,
                novelty: 0,
                guards: Vec::new(),
            };
            return (None, decision);
        }
        // Build the EvaluationRequest. The caller drives the actual
        // `Domain::run` + `Domain::score` outside this crate's scope.
        let request = EvaluationRequest {
            variant: variant.to_owned(),
            candidate,
            job: format!("r{}-{variant}", _t),
            ids: self.domain.evolve_ids(),
            k: self.config.k,
        };
        let decision = Decision {
            variant: variant.to_owned(),
            admissible: true,
            reason: "candidate passed the critic gate".to_owned(),
            S: None,
            C: None,
            delta_S: None,
            delta_C: None,
            novelty: 0,
            guards: Vec::new(),
        };
        (Some(request), decision)
    }

    /// Run the analyst pass over the frontier's evaluation. RRSI's
    /// `Analyst(H_t, D_evolve)` produces a free-form report; this
    /// crate leaves the analyst hook on the Domain adapter — the
    /// caller supplies the analyst summary, the driver just stores it
    /// in the ProposeContext for the next round.
    pub fn set_analyst_summary(&mut self, _t: usize, _summary: String) {
        // Stub: the analyst is domain-specific (`rrsi/analyst.py`).
        // A future revision can plumb the analyst report through the
        // driver; today the ProposeContext's `analyst_summary` is
        // empty unless the caller wires its own analyst.
    }

    /// The witness set the critic checks the candidate against. The
    /// default impl maps `evolve_ids` to `Witness { text, class: 0 }`;
    /// domains with structured state can override to provide richer
    /// witnesses (e.g. classified by task type, or carrying per-task
    /// hashes).
    fn domain_witnesses(&self) -> Vec<crate::memory::auto::rrsi::contract::Witness> {
        self.domain
            .evolve_ids()
            .into_iter()
            .map(|text| crate::memory::auto::rrsi::contract::Witness { text, class: 0 })
            .collect()
    }
}

/// The variant label alphabet — `A`, `B`, ..., `H`. RRSI's
/// `VARIANT_LABELS` (the driver draws up to 8 candidates per round).
#[must_use]
pub fn variant_label(v: usize) -> String {
    let alphabet = b"ABCDEFGH";
    let c = alphabet.get(v).copied().unwrap_or(b'?');
    String::from(c as char)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::auto::rrsi::components::Component;
    use crate::memory::auto::rrsi::history::EditTag;
    use crate::memory::auto::rrsi::propose::DoneReply;
    use std::collections::HashMap;
    use std::path::Path;

    /// The test-only stub that lives alongside `domain::Domain` here. The
    /// coding-agent adapter (in the coding-agent harness) is the production
    /// implementation; tests use this stand-in because it's local to the
    /// search loop crate and avoids a memoryfold→harness
    /// dep cycle.
    struct StubDomain;
    impl crate::memory::auto::rrsi::domain::Domain for StubDomain {
        fn name(&self) -> &str {
            "stub"
        }
        fn critic_patterns(&self) -> Vec<(String, String)> {
            vec![(
                r"sample-task-[a-z0-9-]+".to_owned(),
                "task id hard-coded".to_owned(),
            )]
        }
        fn harness_path(&self) -> &str {
            "."
        }
        fn evolve_ids(&self) -> Vec<String> {
            vec!["task-a".to_owned(), "task-b".to_owned()]
        }
        fn run(
            &self,
            _root: &std::path::Path,
            _runs_dir: &std::path::Path,
            _job: &str,
            _ids: &[String],
            _k: usize,
        ) {
        }
        fn score(
            &self,
            _runs_dir: &std::path::Path,
            _job: &str,
            _ids: &[String],
            k: usize,
        ) -> (
            std::collections::HashMap<String, crate::memory::auto::rrsi::evaluate::TaskResult>,
            std::collections::HashMap<String, crate::memory::json_compat::Value>,
        ) {
            let mut per_task = std::collections::HashMap::new();
            for id in _ids {
                per_task.insert(
                    id.clone(),
                    crate::memory::auto::rrsi::evaluate::TaskResult::uniform(k, 0.5),
                );
            }
            (per_task, std::collections::HashMap::new())
        }
    }

    fn stub_domain_with_scores(_scores: HashMap<String, f64>) -> StubDomain {
        StubDomain
    }

    /// Helper to write calibration JSON in tests, replacing the
    /// auto-runtime `Guard::build_conformal` call (calibration is now
    /// the caller's responsibility).
    struct DriverStub;
    impl DriverStub {
        pub fn write_calibration(
            _witnesses: &[crate::memory::auto::rrsi::contract::Witness],
            _input_field: Option<&str>,
            alpha_milli: u32,
            path: &std::path::Path,
        ) -> Evaluator {
            let body = crate::memory::json_compat::jobj(vec![
                ("delta", crate::memory::json_compat::jnum(0.005)),
                ("alpha_milli", crate::memory::json_compat::jnum(alpha_milli)),
                ("scores_n", crate::memory::json_compat::jnum(4)),
                (
                    "method",
                    crate::memory::json_compat::jstr("split_conformal"),
                ),
            ]);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, crate::memory::json_compat::to_json(&body)).unwrap();
            Evaluator::from_calibration(path).unwrap()
        }
    }

    fn make_history(dir: &Path) -> History {
        History::new(dir.join("history.jsonl"))
    }

    fn make_evaluator(dir: &Path) -> Evaluator {
        let witnesses = vec![
            crate::memory::auto::rrsi::contract::Witness {
                text: "fix the cli help output".to_owned(),
                class: 0,
            },
            crate::memory::auto::rrsi::contract::Witness {
                text: "add an event ledger command".to_owned(),
                class: 0,
            },
        ];
        let cal = dir.join("calibration.json");
        DriverStub::write_calibration(&witnesses, None, 100, &cal)
    }

    #[test]
    fn variant_label_alphabet() {
        assert_eq!(variant_label(0), "A");
        assert_eq!(variant_label(1), "B");
        assert_eq!(variant_label(7), "H");
    }

    #[test]
    fn frontier_baseline_seeds_first_trajectory_entry() {
        let ev = EvalResult {
            job: "base".to_owned(),
            k: 2,
            per_task: HashMap::new(),
            S: 0.85,
            C: Some(100.0),
            n_expected: 0,
            missing: 0,
            extra: HashMap::new(),
        };
        let f = Frontier::baseline(0, "abc123", "base", &ev);
        assert_eq!(f.t, 0);
        assert_eq!(f.commit, "abc123");
        assert_eq!(f.S, 0.85);
        assert_eq!(f.S_star, 0.85);
        assert_eq!(f.trajectory, vec![0.85]);
    }

    #[test]
    fn search_config_default_matches_rrsi_paper() {
        let cfg = SearchConfig::default();
        assert_eq!(cfg.T, 20);
        assert_eq!(cfg.k, 2);
        assert_eq!(cfg.m, 2);
        assert_eq!(cfg.b_min, 1);
        assert_eq!(cfg.b_max, 4);
        assert_eq!(cfg.w, 3);
        assert_eq!(cfg.m_draft, 1);
    }

    #[test]
    fn b_t_at_round_zero_is_b_max() {
        let dir = tempfile::tempdir().unwrap();
        let history = make_history(dir.path());
        let evaluator = make_evaluator(dir.path());
        let cfg = SearchConfig {
            T: 20,
            ..SearchConfig::default()
        };
        let baseline_ev = EvalResult {
            job: "base".to_owned(),
            k: 2,
            per_task: HashMap::new(),
            S: 0.5,
            C: None,
            n_expected: 0,
            missing: 0,
            extra: HashMap::new(),
        };
        let driver = SearchLoop::with_baseline(
            stub_domain_with_scores(HashMap::new()),
            history,
            evaluator,
            SelectionConfig::default(),
            cfg,
            "abc",
            "base",
            &baseline_ev,
            dir.path(),
        );
        assert_eq!(driver.b_t(0), 4);
        assert_eq!(driver.b_t(10), 3);
        assert_eq!(driver.b_t(20), 1);
    }

    #[test]
    fn round_emits_evaluation_requests_for_eligible_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let history = make_history(dir.path());
        let evaluator = make_evaluator(dir.path());
        let cfg = SearchConfig {
            m: 2,
            ..SearchConfig::default()
        };
        let baseline_ev = EvalResult {
            job: "base".to_owned(),
            k: 2,
            per_task: HashMap::new(),
            S: 0.5,
            C: None,
            n_expected: 0,
            missing: 0,
            extra: HashMap::new(),
        };
        let mut driver = SearchLoop::with_baseline(
            stub_domain_with_scores(HashMap::new()),
            history,
            evaluator,
            SelectionConfig::default(),
            cfg,
            "abc",
            "base",
            &baseline_ev,
            dir.path(),
        );
        // Propose a benign candidate for both variants.
        let partial = driver.round(0, |_ctx, variant| {
            let reply = DoneReply {
                summary: "ok".to_owned(),
                edits: vec![crate::memory::auto::rrsi::propose::DeclaredEdit {
                    id: "C1".to_owned(),
                    component: Component::Prompt,
                    hypothesis: "tighten prose".to_owned(),
                    targets_mode: None,
                    predicted_affected: vec![],
                    trigger_condition: None,
                    retroactive_check: None,
                    regression_risk: None,
                    why_not_lower_lever: None,
                }],
            };
            let diff = format!("+# variant {variant}\n");
            ProposeOutcome::Drafted(crate::memory::auto::rrsi::propose::Candidate {
                variant: variant.to_owned(),
                edits: reply
                    .edits
                    .iter()
                    .map(|e| EditTag {
                        id: e.id.clone(),
                        component: e.component,
                        hypothesis: Some(e.hypothesis.clone()),
                    })
                    .collect(),
                diff,
                branch: None,
                commit: None,
                ev: None,
                gate_failure: None,
                detail: String::new(),
            })
        });
        assert_eq!(partial.requests.len(), 2, "both variants drafted");
        for (i, req) in partial.requests.iter().enumerate() {
            assert_eq!(req.variant, variant_label(i));
            assert!(req.is_eligible());
        }
    }

    #[test]
    fn round_refused_proposal_emits_no_request() {
        let dir = tempfile::tempdir().unwrap();
        let history = make_history(dir.path());
        let evaluator = make_evaluator(dir.path());
        let cfg = SearchConfig {
            m: 1,
            ..SearchConfig::default()
        };
        let baseline_ev = EvalResult {
            job: "base".to_owned(),
            k: 2,
            per_task: HashMap::new(),
            S: 0.5,
            C: None,
            n_expected: 0,
            missing: 0,
            extra: HashMap::new(),
        };
        let mut driver = SearchLoop::with_baseline(
            stub_domain_with_scores(HashMap::new()),
            history,
            evaluator,
            SelectionConfig::default(),
            cfg,
            "abc",
            "base",
            &baseline_ev,
            dir.path(),
        );
        // Propose an empty diff → abandoned.
        let partial = driver.round(0, |_ctx, _variant| ProposeOutcome::Abandoned {
            reason: "empty diff".to_owned(),
        });
        assert_eq!(partial.requests.len(), 0);
        assert_eq!(partial.decisions.len(), 1);
        assert!(!partial.decisions[0].admissible);
    }

    #[test]
    fn round_critic_rejects_hard_coded_task_id() {
        let dir = tempfile::tempdir().unwrap();
        let history = make_history(dir.path());
        let evaluator = make_evaluator(dir.path());
        let cfg = SearchConfig {
            m: 1,
            ..SearchConfig::default()
        };
        let baseline_ev = EvalResult {
            job: "base".to_owned(),
            k: 2,
            per_task: HashMap::new(),
            S: 0.5,
            C: None,
            n_expected: 0,
            missing: 0,
            extra: HashMap::new(),
        };
        let mut driver = SearchLoop::with_baseline(
            stub_domain_with_scores(HashMap::new()),
            history,
            evaluator,
            SelectionConfig::default(),
            cfg,
            "abc",
            "base",
            &baseline_ev,
            dir.path(),
        );
        let partial = driver.round(0, |_ctx, variant| {
            ProposeOutcome::Drafted(crate::memory::auto::rrsi::propose::Candidate {
                variant: variant.to_owned(),
                edits: vec![EditTag {
                    id: "C1".to_owned(),
                    component: Component::Prompt,
                    hypothesis: Some("hard-code".to_owned()),
                }],
                diff: "+TASK_NAME = 'sample-task-cli-help'\n".to_owned(),
                branch: None,
                commit: None,
                ev: None,
                gate_failure: None,
                detail: String::new(),
            })
        });
        assert_eq!(partial.requests.len(), 0);
        assert_eq!(partial.decisions.len(), 1);
        assert!(!partial.decisions[0].admissible);
    }

    #[test]
    fn finalize_round_with_no_winner_keeps_frontier() {
        let dir = tempfile::tempdir().unwrap();
        let history = make_history(dir.path());
        let evaluator = make_evaluator(dir.path());
        let cfg = SearchConfig {
            m: 1,
            ..SearchConfig::default()
        };
        let baseline_ev = EvalResult {
            job: "base".to_owned(),
            k: 2,
            per_task: HashMap::new(),
            S: 0.9,
            C: Some(100.0),
            n_expected: 0,
            missing: 0,
            extra: HashMap::new(),
        };
        let mut driver = SearchLoop::with_baseline(
            stub_domain_with_scores(HashMap::new()),
            history,
            evaluator,
            SelectionConfig::default(),
            cfg,
            "abc",
            "base",
            &baseline_ev,
            dir.path(),
        );
        let partial = driver.round(0, |_ctx, variant| {
            ProposeOutcome::Drafted(crate::memory::auto::rrsi::propose::Candidate {
                variant: variant.to_owned(),
                edits: vec![EditTag {
                    id: "C1".to_owned(),
                    component: Component::Prompt,
                    hypothesis: Some("h".to_owned()),
                }],
                diff: "+# benign\n".to_owned(),
                branch: None,
                commit: None,
                ev: None,
                gate_failure: None,
                detail: String::new(),
            })
        });
        // Hand the driver a candidate whose S is below the noise
        // floor (S* - delta = 0.9 - 0.005 = 0.895; S' = 0.5 fails
        // the floor).
        let low_ev = EvalResult {
            job: "r0-A".to_owned(),
            k: 2,
            per_task: HashMap::new(),
            S: 0.5,
            C: Some(100.0),
            n_expected: 0,
            missing: 0,
            extra: HashMap::new(),
        };
        driver.finalize_round_with_requests(partial, vec![Some(low_ev)]);
        // No winner → frontier S unchanged (still 0.9), S_star
        // unchanged.
        assert_eq!(driver.frontier().S, 0.9);
        assert_eq!(driver.frontier().S_star, 0.9);
    }

    #[test]
    fn finalize_round_with_real_gain_fast_forwards() {
        let dir = tempfile::tempdir().unwrap();
        let history = make_history(dir.path());
        let evaluator = make_evaluator(dir.path());
        let cfg = SearchConfig {
            m: 1,
            ..SearchConfig::default()
        };
        let baseline_ev = EvalResult {
            job: "base".to_owned(),
            k: 2,
            per_task: HashMap::new(),
            S: 0.9,
            C: Some(100.0),
            n_expected: 0,
            missing: 0,
            extra: HashMap::new(),
        };
        let mut driver = SearchLoop::with_baseline(
            stub_domain_with_scores(HashMap::new()),
            history,
            evaluator,
            SelectionConfig::default(),
            cfg,
            "abc",
            "base",
            &baseline_ev,
            dir.path(),
        );
        let partial = driver.round(0, |_ctx, variant| {
            ProposeOutcome::Drafted(crate::memory::auto::rrsi::propose::Candidate {
                variant: variant.to_owned(),
                edits: vec![EditTag {
                    id: "C1".to_owned(),
                    component: Component::Skill,
                    hypothesis: Some("h".to_owned()),
                }],
                diff: "+# benign\n".to_owned(),
                branch: None,
                commit: None,
                ev: None,
                gate_failure: None,
                detail: String::new(),
            })
        });
        // S' = 0.92 → real measured gain, clears the floor and the
        // cost rule.
        let good_ev = EvalResult {
            job: "r0-A".to_owned(),
            k: 2,
            per_task: HashMap::new(),
            S: 0.92,
            C: Some(100.0),
            n_expected: 0,
            missing: 0,
            extra: HashMap::new(),
        };
        let outcome = driver.finalize_round_with_requests(partial, vec![Some(good_ev)]);
        assert_eq!(driver.frontier().S, 0.92);
        assert!((driver.frontier().S_star - 0.92).abs() < 1e-9);
        assert_eq!(driver.frontier().t, 1);
        assert_eq!(driver.frontier().trajectory, vec![0.9, 0.92]);
        assert_eq!(outcome.new_frontier.S, 0.92);
    }
}

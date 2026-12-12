//! RRSI harness search loop — Regularized Recursive Self-Improvement of
//! Agent Harnesses (Xia et al., arXiv:2609.24972, Sept 21 2026;
//! google-research/rrsi). Auto's build spine names this loop in S4–S5
//! (symbolic extraction + distillation) but does not own a harness search
//! loop — RRSI is that loop.
//!
//! Eight of RRSI's eleven primitives map to existing Webfold Rust functions:
//!
//! | RRSI primitive                          | Reused from                                                |
//! |-----------------------------------------|------------------------------------------------------------|
//! | Edit history `L_t`, tried `T_t`, recent | [`history::History`] — new code, JSONL-backed              |
//! | yield `g_t`, prune set `B_t`            |                                                            |
//! | Annealed budget `b_t`                   | [`schedule::edit_budget`] / [`schedule::cosine_budget`]    |
//! | Proposer w/ (component, hypothesis,     | [`propose`] — new code (Rust ports the JSON action protocol)|
//! |   diff) tags                            |                                                            |
//! | Structural-component novelty `nu_t`     | [`components::novelty`] over `K_str = {client_tool, skill,  |
//! | over `K_str`                            |   memory, subagent}` — new code                            |
//! | Critic (leakage screen)                 | [`critic`] — reuses [`modelfold::auto::contract::          |
//! |                                         |   regex_scope_check`] for the regex pass; new code for the  |
//! |                                         |   precheck denylist + repair loop                           |
//! | Evaluate in parallel                    | [`evaluate::Run::round`] — reuses [`modelfold::auto::       |
//! |                                         |   contract::differential_replay`] for the per-trial check  |
//! | Noise-adjusted floor, cost rule,        | [`selection`] — reuses [`auto_runtime::Guard::            |
//! | within-band rule, argmax                |   build_conformal`] (split-conformal quantile IS RRSI's     |
//! |                                         |   `delta`)                                                 |
//!
//! The remaining three (proposer, prune_set aggregation, structural
//! novelty) are new code in this module. See [`Domain`] for the
//! per-benchmark adapter trait.
//!
//! What this is NOT, stated plainly:
//! - It does NOT talk to an LLM. The proposer emits diffs through the
//!   [`propose::EditBuilder`] action protocol and the caller is responsible
//!   for wiring the LLM. The LLM is an external mechanism, not part of the
//!   search loop's correctness.
//! - It does NOT run a benchmark. The [`Domain::run`] / [`Domain::score`]
//!   methods are the boundary; this loop drives them.
//! - It does NOT manage git worktrees. Candidates live as `Candidate`
//!   records with a `branch` / `commit` field; the caller is responsible
//!   for the git plumbing, exactly like `rrsi.py`'s `gitops.py` is a
//!   separate module.
//!
//! [`Domain`]: domain::Domain
//! [`auto_runtime::Guard::build_conformal`]: auto_runtime::Guard::build_conformal
//! [`modelfold::auto::contract::differential_replay`]: modelfold::auto::contract::differential_replay
//! [`modelfold::auto::contract::regex_scope_check`]: modelfold::auto::contract::regex_scope_check

// The end-to-end small-fidelity integration test that exercises the
// full pipeline (propose → critic → calibrate → evaluate → select)
// lives at the bottom of the module so it sits next to the public
// re-exports — the test is the canonical example of how the public
// surface composes, and the crate's docstring is its first stop.
#[cfg(test)]
mod integration;

pub mod components;
pub mod critic;
pub mod domain;
pub mod driver;
pub mod evaluate;
pub mod history;
pub mod memory_domain;
pub mod propose;
pub mod schedule;
pub mod selection;

// Re-exports so `auto_passes::rrsi::*` carries the public surface without
// callers needing to know the inner module layout.
pub use components::{novelty, Component, K, K_STR};
pub use critic::{Critic, CriticOutcome, DomainPattern, GenericPattern};
pub use domain::{Domain, DomainError};
pub use driver::{
    variant_label, EvaluationRequest, Frontier, RoundOutcome, SearchConfig, SearchLoop,
};
pub use evaluate::{
    aggregate, classify_recorded_outcomes, no_edit_flip_rates, EvalResult, Evaluator, PairedCounts,
    PairedEvalResult, PairedOutcome, QuestionClass, RoundArtifacts, TaskResult,
};
pub use history::{History, Record};
pub use memory_domain::MemoryHarnessDomain;
pub use propose::{
    Candidate, DeclaredEdit, DoneReply, EditBuilder, ProposeContext, ProposeError, ProposeOutcome,
};
pub use schedule::{budget_table, cosine_budget, edit_budget};
pub use selection::{
    cost_rule, judge, judge_with_evidence, select_round, select_round_with_evidence, Decision,
    PairedEvidence, PairedGate, PairedGateReport, ResolutionReport, SelectionConfig,
};
// selection moved into the auto substrate (it IS the selection side of the
// search loop, not the verdict decision layer). verdict re-exports the same
// types via `verdict::rrsi_selection` for downstream callers that want to
// reach the selection surface from the verdict crate.

// `relative_cost_change` lives in `evaluate` (the empirical side);
// selection's twin is `relative_cost_change` in `tim/verdict`.
// Both modules implement the exact same algebra — the empirical
// copy lives in `evaluate` so callers who only import the empirical
// module do not need to pull the selection module's surface.
pub use evaluate::relative_cost_change;

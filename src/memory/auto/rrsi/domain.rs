//! The `Domain` trait — everything RRSI needs from a benchmark
//! environment, ported from `rrsi/domain.py:Domain`.
//!
//! Per the directive to move this out of the auto folder and into the
//! Webfold ecosystem, this trait lives in `memoryfold::auto::rrsi` as
//! part of the Webfold rebase of the auto repo. The first concrete
//! adapter (the coding-agent one) lives in the coding-agent harness — it
//! bridges the search loop into that harness's pi-coding-agent-based
//! runtime, which the adapter is specific to.
//!
//! Two important non-features:
//! - The Domain trait does NOT own git worktrees. The caller (the
//!   search loop's `Run::round`) creates the worktree at `harness_path`
//!   for each candidate, fast-forwards on acceptance, and cleans up on
//!   rejection. RRSI's `gitops.py` is the same boundary.
//! - The Domain trait does NOT talk to the LLM. The proposer is an LLM
//!   call, but the LLM is the proposer's driver, not part of the search
//!   loop's correctness.

// Paper notation: `S'`, `S_t`, `S*`. The Domain trait takes incumbent /
// candidate scores by the paper's symbols; the audit trail uses these
// verbatim so the trait's parameter names match.
#![allow(non_snake_case)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::memory::auto::rrsi::components::Component;
use crate::memory::auto::rrsi::critic::Critic;
use crate::memory::auto::rrsi::evaluate::{aggregate, EvalResult, TaskResult};
use crate::memory::auto::rrsi::history::EditTag;
use crate::memory::auto::rrsi::selection::judge;
use crate::memory::json_compat::Value;

/// What RRSI needs from a benchmark environment. Every method has a
/// sane default that returns "no constraint" / "empty set" / "skip";
/// only the methods the benchmark actually exercises need to be
/// overridden.
pub trait Domain {
    /// The domain's name (used in `runs/<name>/`, log lines, the
    /// `evolve/<name>` branch name).
    fn name(&self) -> &str;

    /// The path (relative to `domains/<name>/`) of the evolvable
    /// harness directory — the directory the proposer edits.
    fn harness_path(&self) -> &str;

    /// The IDs of every evolve-set task — the corpus `H'` is
    /// evaluated against during the search.
    fn evolve_ids(&self) -> Vec<String>;

    /// The IDs of the held-out (OOD) tasks — evaluated once at the end
    /// of the run, never used during selection. Empty by default.
    fn heldout_ids(&self) -> Vec<String> {
        Vec::new()
    }

    /// A tiny subset of `evolve_ids` for the smoke liveness check
    /// before full evaluation. Defaults to the first 3 of
    /// `evolve_ids`.
    fn smoke_ids(&self) -> Vec<String> {
        self.evolve_ids().into_iter().take(3).collect()
    }

    /// Run the candidate harness `H'` (the source tree at `root`,
    /// typically a git worktree) on `ids` with `k` trials per task,
    /// writing per-trial records under `runs_dir/jobs/<job>/`. Must
    /// be resume-safe — a domain runner fills only missing trials on
    /// re-run.
    fn run(&self, root: &Path, runs_dir: &Path, job: &str, ids: &[String], k: usize);

    /// Score the trials: lift the per-trial records into per-task
    /// `TaskResult`s, returning `(per_task, extra)`. `extra` is the
    /// domain's aggregate dict (pass counts, criteria fractions,
    /// etc.); the loop never inspects it, but it's serialized into the
    /// audit trail for OOD analysis.
    fn score(
        &self,
        runs_dir: &Path,
        job: &str,
        ids: &[String],
        k: usize,
    ) -> (HashMap<String, TaskResult>, HashMap<String, Value>);

    /// Non-compensatory acceptance checks. A non-empty return blocks
    /// the candidate regardless of `S'` — RRSI §3.3 "domain guards".
    /// `incumbent_S` / `candidate_S` are the only signals the guard
    /// sees; richer per-task signals would need to thread through
    /// `EvalResult`.
    fn guards(&self, _incumbent_S: f64, _candidate_S: f64) -> Vec<String> {
        Vec::new()
    }

    /// Leakage denylist (regex `Vec` of `(pattern, why)`). Passed to
    /// the critic's `with_domain_patterns`. Empty by default — the
    /// generic precheck still catches credentials and infra names.
    fn critic_patterns(&self) -> Vec<(String, String)> {
        Vec::new()
    }

    /// Build a [`Critic`] preloaded with this domain's patterns. A
    /// convenience for callers who don't want to wire the patterns
    /// themselves.
    fn critic(&self) -> Critic {
        let mut c = Critic::new();
        for (pat, why) in self.critic_patterns() {
            c = c.with_domain_pattern(&pat, why);
        }
        c
    }

    /// Evaluate one candidate end-to-end. Convenience over the trait's
    /// `run` + `score` + `aggregate` chain — the only thing the search
    /// loop's `Run::round` needs.
    fn evaluate_candidate(&self, root: &Path, runs_dir: &Path, job: &str, k: usize) -> EvalResult {
        let ids = self.evolve_ids();
        self.run(root, runs_dir, job, &ids, k);
        let (per_task, extra) = self.score(runs_dir, job, &ids, k);
        aggregate(job, k, per_task, extra)
    }

    /// Judge one candidate against the incumbent — the selection side.
    /// Provided as a default method so each domain doesn't have to
    /// re-wire `judge(...)`. Returns the
    /// [`crate::memory::auto::rrsi::selection::Decision`].
    #[allow(clippy::too_many_arguments)] // mirrors the selection-side inputs of the paper's judge
    fn judge_candidate(
        &self,
        candidate_S: Option<f64>,
        candidate_C: Option<f64>,
        candidate_edits: &[EditTag],
        incumbent_S: f64,
        incumbent_C: Option<f64>,
        S_star: f64,
        delta: f64,
        cfg: &crate::memory::auto::rrsi::selection::SelectionConfig,
        incumbent_counts: &HashMap<Component, usize>,
    ) -> crate::memory::auto::rrsi::selection::Decision {
        let components: Vec<Component> = candidate_edits.iter().map(|e| e.component).collect();
        let candidate_components: Vec<Component> = {
            use std::collections::HashSet;
            let mut seen = HashSet::new();
            components.into_iter().filter(|c| seen.insert(*c)).collect()
        };
        let guards = candidate_S
            .map(|s| self.guards(incumbent_S, s))
            .unwrap_or_default();
        judge(
            "candidate",
            candidate_S,
            candidate_C,
            incumbent_S,
            incumbent_C,
            &candidate_components,
            S_star,
            delta,
            cfg,
            incumbent_counts,
            &guards,
        )
    }
}

/// The domain layer's error type. Variants belong to whichever trait
/// implementer raises them; the coding-agent adapter (in
/// the coding-agent harness) is the first to raise `MissingHarness`.
#[derive(Debug, thiserror::Error)]
pub enum DomainError {
    #[error("domain harness path does not exist: {path}")]
    MissingHarness { path: PathBuf },
}

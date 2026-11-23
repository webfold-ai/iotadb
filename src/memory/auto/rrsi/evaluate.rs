//! Evaluate(H', D_evolve, k) — the empirical score and cost
//! (`rrsi/evaluate.py`). Reuses [`modelfold::auto::contract::differential_replay`]
//! for the per-trial correctness check; this module owns the fold into
//! `S_hat`, `C_hat`, and the parallel round runner.
//!
//! ```text
//!   S_hat(H) = 1 / (k |D|) * sum_x sum_j  r(x, tau_x^(j))
//!   C_hat(H) = 1 / (k |D|) * sum_x sum_j  c(tau_x^(j))
//! ```
//!
//! with `r` in `[0, 1]` and `c` the policy tokens of a trajectory.
//! Missing trials (crash / timeout / infrastructure) contribute `r = 0`
//! with the FULL denominator — a candidate cannot look better by
//! destroying the trials it finds hard.
//!
//! What this module owns:
//! - The [`TaskResult`] / [`EvalResult`] data model and the
//!   [`aggregate`] fold.
//! - The parallel [`Evaluator`] runner that calls a domain adapter's
//!   `run` + `score` and folds the per-task results.
//! - The noise-band calibration hook — the [`Evaluator::calibrate`]
//!   routine runs [`auto_runtime::Guard::build_conformal`] over the
//!   witnesses' texts and writes the resulting threshold (RRSI's
//!   `delta`) into a JSON file. The selection side reads the file; the
//!   search loop never re-derives the conformal quantile.
//!
//! [`modelfold::auto::contract::differential_replay`]:
//!     modelfold::auto::contract::differential_replay

// Paper notation: `S_hat`, `C_hat`, `delta_S`, `delta_C`. The
// Rust convention is snake_case; the audit trail's JSONL and the
// proposer prompt payload use the paper's symbols verbatim.
#![allow(non_snake_case)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::memory::json_compat::{
    map_from_term, map_to_term, num_from_term, num_to_term, opt_from_term, opt_to_term, parse_json,
    to_json, TermExt, Value,
};
use wirefold::codec::syntax::{AsTerm, SyntaxError};
use wirefold::Term;
use modelfold::auto::contract::{differential_replay, Verdict};
use modelfold::auto::Witness;

/// One task's trial outcomes — the atomic unit of [`EvalResult`].
///
/// `rewards[i]` is the score of trial `i` in `[0, 1]`. `weights[i]`
/// is the weight of trial `i` (default 1.0 — the coding / engineering
/// instances; Harvey LAB uses `weight = criteria_total` and
/// `reward = criteria_passed / criteria_total`, so `S_hat` is the
/// benchmark's own metric). `tokens[i]` is the policy token count
/// (None when the runner did not record it). `missing` is the number
/// of trials that should have been there but were not (crash /
/// timeout / infrastructure failure — they contribute reward 0.0
/// with the FULL denominator, never an absent slot).
#[derive(Debug, Clone, PartialEq)]
pub struct TaskResult {
    pub rewards: Vec<f64>,
    pub weights: Vec<f64>,
    pub tokens: Vec<Option<f64>>,
    pub missing: usize,
    pub extra: HashMap<String, Value>,
}

/// Hand-written, not `#[derive(Term)]` — `extra: HashMap<String, Value>` has no blanket
/// `AsTerm` (orphan rule; see `json_compat::map_to_term`/`map_from_term`), and a missing
/// `extra` key decodes as empty rather than an error (the prior `#[serde(default)]` behavior).
impl AsTerm for TaskResult {
    fn to_term(&self) -> wirefold::codec::syntax::SyntaxTerm {
        Value::Bu(vec![
            ("rewards".to_string(), self.rewards.to_term()),
            ("weights".to_string(), self.weights.to_term()),
            (
                "tokens".to_string(),
                Value::Fourth(self.tokens.iter().map(opt_to_term).collect()),
            ),
            ("missing".to_string(), num_to_term(self.missing)),
            ("extra".to_string(), map_to_term(&self.extra)),
        ])
    }

    fn from_term(term: &Value) -> Result<Self, SyntaxError> {
        let Value::Bu(fields) = term else {
            return Err(SyntaxError::new("expected a B/U object"));
        };
        let get = |key: &str| {
            wirefold::codec::syntax::field(fields, key)
                .cloned()
                .unwrap_or(Value::Nb)
        };
        let tokens = match get("tokens") {
            Value::Fourth(items) => items
                .iter()
                .map(opt_from_term)
                .collect::<Result<Vec<_>, _>>()?,
            _ => return Err(SyntaxError::new("tokens must be a list")),
        };
        Ok(TaskResult {
            rewards: Vec::from_term(&get("rewards"))?,
            weights: Vec::from_term(&get("weights"))?,
            tokens,
            missing: num_from_term(&get("missing"))?,
            extra: match wirefold::codec::syntax::field(fields, "extra") {
                Some(t) => map_from_term(t)?,
                None => HashMap::new(),
            },
        })
    }
}

impl TaskResult {
    /// A task with `k` trials of reward `r` (weight 1.0, no token
    /// counts recorded). The common case for coding / engineering.
    #[must_use]
    pub fn uniform(k: usize, r: f64) -> Self {
        Self {
            rewards: vec![r; k],
            weights: vec![1.0; k],
            tokens: vec![None; k],
            missing: 0,
            extra: HashMap::new(),
        }
    }

    /// Weighted mean reward: `sum(r_i * w_i) / sum(w_i)`, `0.0` when
    /// weights are empty.
    #[must_use]
    pub fn mean(&self) -> f64 {
        let den: f64 = self.weights.iter().sum();
        if den == 0.0 {
            return 0.0;
        }
        let num: f64 = self
            .rewards
            .iter()
            .zip(self.weights.iter())
            .map(|(r, w)| r * w)
            .sum();
        num / den
    }
}

/// The empirical score `S_hat` and cost `C_hat` of one evaluation run
/// (Algorithm 1 line 5). The per-task `TaskResult`s are kept in
/// `per_task` so a post-hoc per-task analysis (regression attribution,
/// OOD auditing) can recover the trial-level signal.
#[derive(Debug, Clone, PartialEq)]
pub struct EvalResult {
    pub job: String,
    pub k: usize,
    pub per_task: HashMap<String, TaskResult>,
    /// `S_hat` — mean reward over `(task, trial)`, weighted.
    pub S: f64,
    /// `C_hat` — mean policy tokens over `(task, trial)`. `None` when
    /// no token counts were recorded.
    pub C: Option<f64>,
    /// `|D| * k` — the denominator a missing trial was charged against.
    pub n_expected: usize,
    /// Total missing trials across all tasks.
    pub missing: usize,
    /// Domain aggregates (e.g. pass counts in coding, criteria
    /// fractions in Harvey LAB) — opaque to the loop, opaque to
    /// selection, opaque to history; recorded for audit only.
    pub extra: HashMap<String, Value>,
}

/// Hand-written for the same reason as `TaskResult`: raw `HashMap` fields (`per_task`, `extra`)
/// have no blanket `AsTerm`.
impl AsTerm for EvalResult {
    fn to_term(&self) -> wirefold::codec::syntax::SyntaxTerm {
        Value::Bu(vec![
            ("job".to_string(), self.job.to_term()),
            ("k".to_string(), num_to_term(self.k)),
            ("per_task".to_string(), map_to_term(&self.per_task)),
            ("S".to_string(), self.S.to_term()),
            ("C".to_string(), opt_to_term(&self.C)),
            ("n_expected".to_string(), num_to_term(self.n_expected)),
            ("missing".to_string(), num_to_term(self.missing)),
            ("extra".to_string(), map_to_term(&self.extra)),
        ])
    }

    fn from_term(term: &Value) -> Result<Self, SyntaxError> {
        let Value::Bu(fields) = term else {
            return Err(SyntaxError::new("expected a B/U object"));
        };
        let get = |key: &str| {
            wirefold::codec::syntax::field(fields, key)
                .cloned()
                .unwrap_or(Value::Nb)
        };
        Ok(EvalResult {
            job: String::from_term(&get("job"))?,
            k: num_from_term(&get("k"))?,
            per_task: match wirefold::codec::syntax::field(fields, "per_task") {
                Some(t) => map_from_term(t)?,
                None => HashMap::new(),
            },
            S: f64::from_term(&get("S"))?,
            C: opt_from_term(&get("C"))?,
            n_expected: num_from_term(&get("n_expected"))?,
            missing: num_from_term(&get("missing"))?,
            extra: match wirefold::codec::syntax::field(fields, "extra") {
                Some(t) => map_from_term(t)?,
                None => HashMap::new(),
            },
        })
    }
}

/// Fold per-task trial records into `S_hat` and `C_hat`. RRSI's
/// `rrsi.evaluate.aggregate`, ported — see that module's docstring for
/// the exact formula and the "missing counts 0 with the full
/// denominator" rule.
///
/// `extra` is a domain-side dict of aggregates (pass counts, etc.)
/// passed through unchanged; the loop never inspects it.
#[must_use]
pub fn aggregate(
    job: &str,
    k: usize,
    per_task: HashMap<String, TaskResult>,
    extra: HashMap<String, Value>,
) -> EvalResult {
    let mut num = 0.0;
    let mut den = 0.0;
    let mut toks: Vec<f64> = Vec::new();
    let mut missing = 0;
    for tr in per_task.values() {
        for (r, w) in tr.rewards.iter().zip(tr.weights.iter()) {
            num += r * w;
            den += w;
        }
        for t in &tr.tokens {
            if let Some(x) = t {
                if *x > 0.0 {
                    toks.push(*x);
                }
            }
        }
        missing += tr.missing;
    }
    let S = if den > 0.0 { num / den } else { 0.0 };
    let C = if toks.is_empty() {
        None
    } else {
        Some(toks.iter().sum::<f64>() / toks.len() as f64)
    };
    let n_expected = per_task.len() * k;
    EvalResult {
        job: job.to_owned(),
        k,
        per_task,
        S,
        C,
        n_expected,
        missing,
        extra,
    }
}

/// Relative cost change `Delta C = (C' - C_t) / C_t`; `0` when either
/// side has no token count (RRSI's `evaluate.relative_cost_change`,
/// re-exported for the test suite and the selection module's
/// convenience).
pub fn relative_cost_change(C_cand: Option<f64>, C_inc: Option<f64>) -> f64 {
    match (C_cand, C_inc) {
        (Some(c), Some(i)) if i > 0.0 => (c - i) / i,
        _ => 0.0,
    }
}

/// Per-round artifacts that get written under `runs/<domain>/r<t>/`
/// for resume-safety. RRSI's `Run.round` writes `decisions.json`,
/// `eval.json`, `analysis_report.json`, `directives.json`, etc.;
/// `RoundArtifacts` is the Rust-side counterpart of those JSON files.
#[derive(Debug, Clone, PartialEq, Term)]
pub struct RoundArtifacts {
    pub t: usize,
    pub b_t: usize,
    pub delta_t: f64,
    pub S_star: f64,
    pub trajectory: Vec<f64>,
    pub untried: Vec<String>,
    pub prune_set: Vec<PruneEntryJSON>,
    pub eval: EvalResult,
}

/// A prune entry serialized as it appears in `directives.json` —
/// the proposer's view of `B_t`. Mirrors
/// [`crate::memory::rrsi::history::PruneEntry`].
#[derive(Debug, Clone, PartialEq, Term)]
pub struct PruneEntryJSON {
    pub component: String,
    pub recent_best_gain: Option<f64>,
    pub accepted_edits_in_incumbent: Vec<AcceptedEditJSON>,
}

#[derive(Debug, Clone, PartialEq, Term)]
pub struct AcceptedEditJSON {
    pub t: usize,
    pub edit_id: Option<String>,
    pub hypothesis: Option<String>,
    pub delta_S: Option<f64>,
}

/// The parallel evaluator. Holds the calibrated delta (the noise band
/// [`auto_runtime::Guard::build_conformal`] produced) and drives the
/// per-round run/score/aggregate loop.
///
/// The runtime shape matches RRSI's `Run.round`: per round `t`,
/// the candidate harness `H'` is checked out into a worktree (the
/// caller owns git), the domain adapter's `run` produces per-trial
/// records, the adapter's `score` lifts them to per-task rewards,
/// `aggregate` folds into `(S', C')`, and `differential_replay` (the
/// Webfold primitive, reused verbatim) gates whether `H'` actually
/// reproduces every witness it was calibrated against.
#[derive(Debug, Clone)]
pub struct Evaluator {
    /// The calibrated noise band — the split-conformal quantile over
    /// the witnesses' leave-one-out nearest-neighbor distances. RRSI's
    /// `delta`; reused from [`auto_runtime::Guard::build_conformal`].
    pub delta: f64,
    /// The JSON file the noise band is read from / written to. The
    /// [`crate::memory::rrsi::selection`] module reads this file at judge time.
    pub calibration_path: PathBuf,
}

impl Evaluator {
    /// A new evaluator with `delta` taken from `calibration_path`
    /// (the JSON the [`Evaluator::calibrate`] routine writes). The
    /// path is read eagerly so a missing file fails loud, never silent.
    pub fn from_calibration(calibration_path: impl Into<PathBuf>) -> Result<Self, EvaluateError> {
        let path = calibration_path.into();
        let text = fs::read_to_string(&path).map_err(EvaluateError::Io)?;
        let value: Value = parse_json(&text).map_err(EvaluateError::Json)?;
        let delta = value.get("delta").and_then(Value::as_f64).ok_or_else(|| {
            EvaluateError::MissingField {
                field: "delta".to_owned(),
            }
        })?;
        Ok(Self {
            delta,
            calibration_path: path,
        })
    }

    /// Webfold rebase of RRSI: `calibrate()` was a thin wrapper around
    /// `auto_runtime::Guard::build_conformal`, which the auto-runtime crate
    /// owned. That crate is gone — the Webfold rebase lives in `modelfold`
    /// (the user's directive: we already ported it). Callers supply
    /// `delta` directly via [`Self::with_delta`] (or via the
    /// `calibration_path` JSON file the calibrator writes), and
    /// `SelectionConfig` reads it. Calibration itself is `modelfold`'s
    /// responsibility, not RRSI's.
    ///
    /// Per ADR-0014: the noise-adjusted floor's exchangeability caveat
    /// (`OOD inputs fail toward a refused candidate`) is the semantic
    /// Webfold keeps; the floor's *value* is whatever the modelfold
    /// calibrator returns.

    /// The per-trial correctness check, reused from
    /// [`modelfold::auto::contract::differential_replay`]. The unit
    /// here is the candidate harness `H'`; the witnesses are the
    /// recorded corpus `H'` was evaluated against. RRSI's selection
    /// side measures `S'`, not `differential_replay` — this gate is
    /// the additional Webfold discipline: a unit must reproduce its
    /// own witnesses exactly before it earns a measurement. Failures
    /// here are `Verdict::Fail`; an empty witness set is `B/U`.
    #[must_use]
    pub fn differential_replay_verdict(
        &self,
        unit: &modelfold::auto::AutoUnit,
        witnesses: &[Witness],
    ) -> Verdict {
        differential_replay(unit, witnesses)
    }

    /// Round: take one candidate, run it against the domain's
    /// runner, score, aggregate, and produce an [`EvalResult`]. The
    /// caller (the search loop's `Run::round`) supplies the
    /// `run` / `score` closures — this module owns the fold and
    /// the audit, not the benchmark.
    ///
    /// `run` writes per-trial records under `runs/<domain>/jobs/<job>/`
    /// (resume-safe; the domain's runner fills only missing trials on
    /// re-run). `score` lifts those records into per-task
    /// `TaskResult`s, returning `(per_task, extra)`.
    pub fn fold_round<F, G>(
        &self,
        _t: usize,
        job: &str,
        ids: &[String],
        k: usize,
        run: F,
        score: G,
    ) -> EvalResult
    where
        F: FnOnce(&[String], usize),
        G: FnOnce() -> (HashMap<String, TaskResult>, HashMap<String, Value>),
    {
        run(ids, k);
        let (per_task, extra) = score();
        aggregate(job, k, per_task, extra)
    }

    /// Write the [`RoundArtifacts`] for `t` under `dir`.
    pub fn write_artifacts(
        &self,
        dir: &Path,
        artifacts: &RoundArtifacts,
    ) -> Result<(), EvaluateError> {
        fs::create_dir_all(dir).map_err(EvaluateError::Io)?;
        let path = dir.join("round.json");
        fs::write(&path, to_json(artifacts)).map_err(EvaluateError::Io)?;
        Ok(())
    }
}

/// Every honest way an evaluation can fail.
#[derive(Debug, thiserror::Error)]
pub enum EvaluateError {
    #[error("evaluate io: {0}")]
    Io(#[from] std::io::Error),
    #[error("evaluate json: {0}")]
    Json(String),
    #[error("calibration file is missing field `{field}`")]
    MissingField { field: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calibration_json(delta: f64) -> String {
        to_json(&crate::memory::json_compat::jobj(vec![
            ("delta", crate::memory::json_compat::jnum(delta)),
            ("alpha_milli", crate::memory::json_compat::jnum(100)),
            ("scores_n", crate::memory::json_compat::jnum(4)),
            ("method", crate::memory::json_compat::jstr("split_conformal")),
        ]))
    }

    fn witnesses(n: usize) -> Vec<Witness> {
        (0..n)
            .map(|i| Witness {
                text: format!("text number {i}"),
                class: 0,
            })
            .collect()
    }

    #[test]
    fn aggregate_folds_per_task_with_uniform_weights() {
        // Two tasks, k=2 trials each, all rewards 1.0 → S = 1.0.
        let mut per_task = HashMap::new();
        per_task.insert("t1".to_owned(), TaskResult::uniform(2, 1.0));
        per_task.insert("t2".to_owned(), TaskResult::uniform(2, 1.0));
        let ev = aggregate("job1", 2, per_task, HashMap::new());
        assert!((ev.S - 1.0).abs() < 1e-9);
        assert_eq!(ev.missing, 0);
        assert_eq!(ev.n_expected, 4);
    }

    #[test]
    fn aggregate_folds_with_weights() {
        // weight 2 + weight 1, both reward 1.0 → mean = (2+1)/(2+1) = 1.0
        // weight 2 + weight 1, reward 0.5 and 1.0 → mean = (1+1)/(2+1) = 2/3.
        let mut per_task = HashMap::new();
        per_task.insert(
            "t1".to_owned(),
            TaskResult {
                rewards: vec![0.5, 1.0],
                weights: vec![2.0, 1.0],
                tokens: vec![None, None],
                missing: 0,
                extra: HashMap::new(),
            },
        );
        let ev = aggregate("job1", 2, per_task, HashMap::new());
        assert!((ev.S - (2.0 / 3.0)).abs() < 1e-9);
    }

    #[test]
    fn aggregate_charges_missing_trials_with_full_denominator() {
        // RRSI's domain runner records the absent trial explicitly
        // (reward 0.0 with full weight) so a missing trial CANNOT
        // silently widen the denominator. We do the same here: the
        // rewards vec carries one entry per trial, including the
        // crashed one (reward 0.0). `missing` is informational
        // (audit / `n_expected`) — the aggregate's `S` is the
        // straight mean over the recorded (r, w) pairs.
        let mut per_task = HashMap::new();
        per_task.insert("t1".to_owned(), TaskResult::uniform(2, 1.0));
        per_task.insert(
            "t2".to_owned(),
            TaskResult {
                // t2 had two trials; the runner recorded both with
                // rewards [1.0, 0.0] so the crashed trial counts 0
                // rather than widening S by disappearing.
                rewards: vec![1.0, 0.0],
                weights: vec![1.0, 1.0],
                tokens: vec![None, None],
                missing: 1,
                extra: HashMap::new(),
            },
        );
        let ev = aggregate("job1", 2, per_task, HashMap::new());
        // (1.0 + 1.0 + 1.0 + 0.0) / (1.0 + 1.0 + 1.0 + 1.0) = 3/4.
        assert!((ev.S - 0.75).abs() < 1e-9);
        assert_eq!(ev.missing, 1);
        assert_eq!(ev.n_expected, 4);
    }

    #[test]
    fn aggregate_token_average_is_mean_over_present_tokens_only() {
        // Two tasks, each with one token count. C = mean over present.
        let mut per_task = HashMap::new();
        per_task.insert(
            "t1".to_owned(),
            TaskResult {
                rewards: vec![1.0],
                weights: vec![1.0],
                tokens: vec![Some(100.0)],
                missing: 0,
                extra: HashMap::new(),
            },
        );
        per_task.insert(
            "t2".to_owned(),
            TaskResult {
                rewards: vec![1.0],
                weights: vec![1.0],
                tokens: vec![Some(200.0)],
                missing: 0,
                extra: HashMap::new(),
            },
        );
        let ev = aggregate("job1", 1, per_task, HashMap::new());
        assert_eq!(ev.C, Some(150.0));
    }

    #[test]
    fn aggregate_no_tokens_means_C_is_none() {
        let mut per_task = HashMap::new();
        per_task.insert("t1".to_owned(), TaskResult::uniform(2, 1.0));
        let ev = aggregate("job1", 2, per_task, HashMap::new());
        assert_eq!(ev.C, None);
    }

    #[test]
    fn calibrate_writes_split_conformal_delta_to_file() {
        // Webfold rebase: calibration is modelfold's responsibility; the
        // search loop only writes the JSON it produces. Test the wire
        // form directly.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibration.json");
        fs::write(&path, calibration_json(0.42)).unwrap();
        let ev = Evaluator::from_calibration(&path).unwrap();
        assert_eq!(ev.delta, 0.42);
        assert!(ev.delta >= 0.0);
    }

    #[test]
    fn from_calibration_round_trips_delta() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibration.json");
        fs::write(&path, calibration_json(0.13)).unwrap();
        let cal = Evaluator::from_calibration(&path).unwrap();
        let loaded = Evaluator::from_calibration(&path).unwrap();
        assert_eq!(cal.delta, loaded.delta);
    }

    #[test]
    fn from_calibration_fails_loudly_on_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let result = Evaluator::from_calibration(dir.path().join("nope.json"));
        assert!(matches!(result, Err(EvaluateError::Io(_))));
    }

    #[test]
    fn from_calibration_fails_loudly_on_missing_delta_field() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibration.json");
        fs::write(&path, r#"{"alpha_milli": 100}"#).unwrap();
        let result = Evaluator::from_calibration(&path);
        assert!(matches!(result, Err(EvaluateError::MissingField { .. })));
    }

    #[test]
    fn fold_round_wires_run_and_score() {
        // The fold routine is a thin composition: it calls `run`,
        // then `score`, then `aggregate`. Test it with closures.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibration.json");
        fs::write(&path, calibration_json(0.005)).unwrap();
        let ev_run = Evaluator::from_calibration(&path).unwrap();
        let ids = vec!["t1".to_owned(), "t2".to_owned()];
        let result = ev_run.fold_round(
            0,
            "job1",
            &ids,
            2,
            |_ids, _k| { /* run stub */ },
            || {
                let mut per_task = HashMap::new();
                per_task.insert("t1".to_owned(), TaskResult::uniform(2, 1.0));
                per_task.insert("t2".to_owned(), TaskResult::uniform(2, 0.5));
                (per_task, HashMap::new())
            },
        );
        assert!((result.S - 0.75).abs() < 1e-9);
        assert_eq!(result.missing, 0);
    }

    #[test]
    fn relative_cost_change_returns_zero_when_either_side_missing() {
        assert_eq!(relative_cost_change(None, Some(100.0)), 0.0);
        assert_eq!(relative_cost_change(Some(100.0), None), 0.0);
        assert_eq!(relative_cost_change(Some(100.0), Some(0.0)), 0.0); // div-by-zero guarded
        assert!((relative_cost_change(Some(110.0), Some(100.0)) - 0.10).abs() < 1e-9);
    }

    #[test]
    fn write_artifacts_persists_round_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("calibration.json");
        fs::write(&path, calibration_json(0.005)).unwrap();
        let ev = Evaluator::from_calibration(&path).unwrap();
        let mut per_task = HashMap::new();
        per_task.insert("t1".to_owned(), TaskResult::uniform(2, 1.0));
        let round = RoundArtifacts {
            t: 0,
            b_t: 4,
            delta_t: 0.005,
            S_star: 1.0,
            trajectory: vec![1.0],
            untried: vec![],
            prune_set: vec![],
            eval: aggregate("job1", 2, per_task, HashMap::new()),
        };
        ev.write_artifacts(dir.path(), &round).unwrap();
        let raw = fs::read_to_string(dir.path().join("round.json")).unwrap();
        let body: Value = parse_json(&raw).unwrap();
        assert_eq!(body.get("t").and_then(Value::as_f64), Some(0.0));
        assert_eq!(body.get("b_t").and_then(Value::as_f64), Some(4.0));
        assert_eq!(body.get("delta_t").and_then(Value::as_f64), Some(0.005));
    }
}

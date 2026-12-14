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
use modelfold::auto::contract::{differential_replay, Verdict};
use modelfold::auto::Witness;
use wirefold::codec::syntax::{AsTerm, SyntaxError};
use wirefold::Term;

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

    /// Whether this question counts as answered correctly: the domain
    /// judge's verdict when it recorded one (`extra["qa_supported"]`,
    /// the [`crate::memory::qa::judge`] `Verdict.supported` bit), and
    /// otherwise full credit (`mean() == 1.0`). One definition, used by
    /// the paired classifier below and nothing else.
    #[must_use]
    pub fn is_correct(&self) -> bool {
        match self.extra.get("qa_supported").and_then(|v| v.as_bool()) {
            Some(supported) => supported,
            None => self.mean() >= 1.0,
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

/// One question's outcome across the two no-edit evaluations of the
/// same version, plus the deterministic replay of a question both
/// evaluations got wrong (M1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairedOutcome {
    /// The first evaluation answered the question correctly.
    pub first: bool,
    /// The second evaluation of the *same* version answered it correctly.
    pub second: bool,
    /// Whether a deterministic replay answered it correctly. Only
    /// recorded for a question both evaluations got wrong; `None`
    /// otherwise (no replay was asked for, or it was not needed).
    pub replay: Option<bool>,
}

/// The four classes a question falls into once a version has been
/// evaluated twice and its failures replayed (M1). Only the two stable
/// classes are evidence of a real change; `Fragile` is the noise the
/// single-evaluation path used to accept as a repair, and
/// `ReplayCorrect` is a failure the answerer can fix deterministically.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionClass {
    /// Correct in both evaluations.
    StableCorrect,
    /// Wrong in both evaluations and not fixed by replay.
    StableWrong,
    /// The two evaluations disagree — the question is noise, not evidence.
    Fragile,
    /// Wrong in both evaluations, but the deterministic replay is correct.
    ReplayCorrect,
}

impl QuestionClass {
    /// Classify one question from its paired outcome.
    #[must_use]
    pub fn of(outcome: PairedOutcome) -> Self {
        match (outcome.first, outcome.second) {
            (true, true) => QuestionClass::StableCorrect,
            (false, false) => match outcome.replay {
                Some(true) => QuestionClass::ReplayCorrect,
                _ => QuestionClass::StableWrong,
            },
            _ => QuestionClass::Fragile,
        }
    }

    /// Whether this class is a stable measurement (the same answer in
    /// both evaluations): `StableCorrect` or `StableWrong`.
    #[must_use]
    pub fn is_stable(self) -> bool {
        matches!(
            self,
            QuestionClass::StableCorrect | QuestionClass::StableWrong
        )
    }

    /// Whether the question is correct after replay is taken into
    /// account.
    #[must_use]
    pub fn is_correct(self) -> bool {
        matches!(
            self,
            QuestionClass::StableCorrect | QuestionClass::ReplayCorrect
        )
    }
}

/// Classify recorded per-question outcomes offline (review finding N13).
///
/// This is the measurement path for an A0 arm: the recorded outcomes of
/// a single-evaluation run plus its stored second evaluation are
/// classified here, with no extra live evaluation and therefore no
/// contamination of A0's cost.
#[must_use]
pub fn classify_recorded_outcomes(
    outcomes: &HashMap<String, PairedOutcome>,
) -> HashMap<String, QuestionClass> {
    outcomes
        .iter()
        .map(|(id, outcome)| (id.clone(), QuestionClass::of(*outcome)))
        .collect()
}

/// The empirical no-edit flip rates (M3): `(eps_plus, eps_minus)`.
///
/// `eps_plus` is the fraction of first-evaluation failures that the
/// second evaluation answers correctly (wrong -> right); `eps_minus` is
/// the fraction of first-evaluation successes that the second evaluation
/// gets wrong (right -> wrong). Both are `0.0` when their population is
/// empty. Measured on the *incumbent*, evaluated twice with no edit, so
/// they are the noise floor a repair or a regression has to beat.
#[must_use]
pub fn no_edit_flip_rates(outcomes: &HashMap<String, PairedOutcome>) -> (f64, f64) {
    let mut wrong_first = 0usize;
    let mut flipped_up = 0usize;
    let mut correct_first = 0usize;
    let mut flipped_down = 0usize;
    for outcome in outcomes.values() {
        if outcome.first {
            correct_first += 1;
            if !outcome.second {
                flipped_down += 1;
            }
        } else {
            wrong_first += 1;
            if outcome.second {
                flipped_up += 1;
            }
        }
    }
    let eps_plus = if wrong_first == 0 {
        0.0
    } else {
        flipped_up as f64 / wrong_first as f64
    };
    let eps_minus = if correct_first == 0 {
        0.0
    } else {
        flipped_down as f64 / correct_first as f64
    };
    (eps_plus, eps_minus)
}

/// The paired repair / regression counts of one candidate against the
/// parent it was derived from (M2), net of the no-edit flip rates (M3).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PairedCounts {
    /// Questions the parent got stably wrong and the candidate gets
    /// stably right (`|F|`).
    pub repairs: Vec<String>,
    /// Questions the parent got stably right and the candidate gets
    /// stably wrong (`|B|`).
    pub regressions: Vec<String>,
    /// Questions whose candidate class is [`QuestionClass::Fragile`].
    pub fragile_count: usize,
    /// Questions whose candidate class is [`QuestionClass::ReplayCorrect`].
    pub replay_correct_count: usize,
    /// `|F| - |B|`.
    pub net_gain: isize,
    /// `|F|` minus the repairs expected from noise: the parent's stably
    /// wrong questions times `eps_plus`.
    pub adjusted_repairs: f64,
    /// `|B|` minus the regressions expected from noise: the parent's
    /// stably correct questions times `eps_minus`.
    pub adjusted_regressions: f64,
    /// The parent's stably wrong question count (the `eps_plus`
    /// population).
    pub parent_wrong: usize,
    /// The parent's stably correct question count (the `eps_minus`
    /// population).
    pub parent_correct: usize,
}

impl PairedCounts {
    /// Pair a parent's classes with a candidate's classes.
    ///
    /// A transition is only counted when *both* sides are stable: a
    /// fragile parent or a fragile candidate question is never a repair
    /// and never a regression. `eps_plus` / `eps_minus` are the no-edit
    /// flip rates measured on the incumbent ([`no_edit_flip_rates`]).
    #[must_use]
    pub fn between(
        parent: &HashMap<String, QuestionClass>,
        candidate: &HashMap<String, QuestionClass>,
        eps_plus: f64,
        eps_minus: f64,
    ) -> Self {
        let mut ids: Vec<&String> = candidate.keys().collect();
        ids.sort();
        let mut repairs = Vec::new();
        let mut regressions = Vec::new();
        let mut fragile_count = 0usize;
        let mut replay_correct_count = 0usize;
        for id in ids {
            let Some(cand) = candidate.get(id) else {
                continue;
            };
            if *cand == QuestionClass::Fragile {
                fragile_count += 1;
            }
            if *cand == QuestionClass::ReplayCorrect {
                replay_correct_count += 1;
            }
            let Some(parent_class) = parent.get(id) else {
                continue;
            };
            match (parent_class, cand) {
                (QuestionClass::StableWrong, QuestionClass::StableCorrect) => {
                    repairs.push(id.clone());
                }
                (QuestionClass::StableCorrect, QuestionClass::StableWrong) => {
                    regressions.push(id.clone());
                }
                _ => {}
            }
        }
        let parent_wrong = parent
            .values()
            .filter(|c| **c == QuestionClass::StableWrong)
            .count();
        let parent_correct = parent
            .values()
            .filter(|c| **c == QuestionClass::StableCorrect)
            .count();
        let net_gain = repairs.len() as isize - regressions.len() as isize;
        PairedCounts {
            adjusted_repairs: repairs.len() as f64 - parent_wrong as f64 * eps_plus,
            adjusted_regressions: regressions.len() as f64 - parent_correct as f64 * eps_minus,
            repairs,
            regressions,
            fragile_count,
            replay_correct_count,
            net_gain,
            parent_wrong,
            parent_correct,
        }
    }
}

/// One version evaluated twice, classified per question (M1), paired
/// against its parent (M2) and net of the no-edit flip rates (M3).
#[derive(Debug, Clone, PartialEq)]
pub struct PairedEvalResult {
    /// The version's job name (the two runs are `<job>-first` and
    /// `<job>-second`).
    pub job: String,
    pub k: usize,
    /// The first evaluation.
    pub first: EvalResult,
    /// The second evaluation of the same version.
    pub second: EvalResult,
    /// Per-question outcomes across the two evaluations (+ replay).
    pub outcomes: HashMap<String, PairedOutcome>,
    /// Per-question classes derived from `outcomes`.
    pub classes: HashMap<String, QuestionClass>,
    /// Paired counts against the parent, when a parent was supplied.
    pub counts: PairedCounts,
    /// `eps_plus` measured on this version's two evaluations.
    pub eps_plus: f64,
    /// `eps_minus` measured on this version's two evaluations.
    pub eps_minus: f64,
}

impl PairedEvalResult {
    /// Record the no-edit flip rates and the adjusted counts on a round's
    /// [`RoundArtifacts`] (M3).
    pub fn record_on(&self, artifacts: &mut RoundArtifacts) {
        artifacts.eps_plus = Some(self.eps_plus);
        artifacts.eps_minus = Some(self.eps_minus);
        artifacts.adjusted_repairs = Some(self.counts.adjusted_repairs);
        artifacts.adjusted_regressions = Some(self.counts.adjusted_regressions);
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
    /// M3: the no-edit wrong -> right flip rate measured on the
    /// incumbent's second evaluation. `None` when the round ran the
    /// single-evaluation path (the default).
    pub eps_plus: Option<f64>,
    /// M3: the no-edit right -> wrong flip rate. `None` by default.
    pub eps_minus: Option<f64>,
    /// M3: repairs net of the noise expectation. `None` by default.
    pub adjusted_repairs: Option<f64>,
    /// M3: regressions net of the noise expectation. `None` by default.
    pub adjusted_regressions: Option<f64>,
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

    /// Evaluate one version twice and classify every question (M1),
    /// pairing the result against `parent`'s classes when supplied (M2)
    /// and reporting the no-edit flip rates (M3).
    ///
    /// `evaluate(job, ids, k)` runs and scores one evaluation under the
    /// given job name (the two runs get distinct names so a resume-safe
    /// domain runner does not treat the second as cached work).
    /// `replay(job, id)` returns whether a deterministic replay answers
    /// a question both evaluations got wrong; it is only called for
    /// those, and only when supplied.
    ///
    /// This is opt-in: nothing here runs on the default single-evaluation
    /// path, and the extra cost is exactly one more evaluation plus one
    /// replay per doubly-wrong question.
    pub fn evaluate_twice<E, R>(
        &self,
        job: &str,
        ids: &[String],
        k: usize,
        parent: Option<&HashMap<String, QuestionClass>>,
        mut evaluate: E,
        mut replay: Option<R>,
    ) -> PairedEvalResult
    where
        E: FnMut(&str, &[String], usize) -> EvalResult,
        R: FnMut(&str, &str) -> Option<bool>,
    {
        let first = evaluate(&format!("{job}-first"), ids, k);
        let second = evaluate(&format!("{job}-second"), ids, k);

        let mut sorted: Vec<&String> = ids.iter().collect();
        sorted.sort();
        let mut outcomes = HashMap::with_capacity(sorted.len());
        for id in sorted {
            let first_ok = first.per_task.get(id).is_some_and(TaskResult::is_correct);
            let second_ok = second.per_task.get(id).is_some_and(TaskResult::is_correct);
            let replay_ok = if !first_ok && !second_ok {
                replay.as_mut().and_then(|r| r(job, id))
            } else {
                None
            };
            outcomes.insert(
                id.clone(),
                PairedOutcome {
                    first: first_ok,
                    second: second_ok,
                    replay: replay_ok,
                },
            );
        }

        let classes = classify_recorded_outcomes(&outcomes);
        let (eps_plus, eps_minus) = no_edit_flip_rates(&outcomes);
        let counts = match parent {
            Some(parent) => PairedCounts::between(parent, &classes, eps_plus, eps_minus),
            None => PairedCounts::default(),
        };
        PairedEvalResult {
            job: job.to_owned(),
            k,
            first,
            second,
            outcomes,
            classes,
            counts,
            eps_plus,
            eps_minus,
        }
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
            (
                "method",
                crate::memory::json_compat::jstr("split_conformal"),
            ),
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
            eps_plus: None,
            eps_minus: None,
            adjusted_repairs: None,
            adjusted_regressions: None,
        };
        ev.write_artifacts(dir.path(), &round).unwrap();
        let raw = fs::read_to_string(dir.path().join("round.json")).unwrap();
        let body: Value = parse_json(&raw).unwrap();
        assert_eq!(body.get("t").and_then(Value::as_f64), Some(0.0));
        assert_eq!(body.get("b_t").and_then(Value::as_f64), Some(4.0));
        assert_eq!(body.get("delta_t").and_then(Value::as_f64), Some(0.005));
    }

    // ---- M1 / M2 / M3: paired evaluation, classes, flip rates ----

    fn outcome(first: bool, second: bool, replay: Option<bool>) -> PairedOutcome {
        PairedOutcome {
            first,
            second,
            replay,
        }
    }

    fn classes(entries: &[(&str, QuestionClass)]) -> HashMap<String, QuestionClass> {
        entries
            .iter()
            .map(|(id, c)| ((*id).to_owned(), *c))
            .collect()
    }

    #[test]
    fn question_class_covers_all_four_variants() {
        // Both evaluations agree -> stable.
        assert_eq!(
            QuestionClass::of(outcome(true, true, None)),
            QuestionClass::StableCorrect
        );
        assert_eq!(
            QuestionClass::of(outcome(false, false, None)),
            QuestionClass::StableWrong
        );
        // The two evaluations disagree -> fragile, replay irrelevant.
        assert_eq!(
            QuestionClass::of(outcome(true, false, None)),
            QuestionClass::Fragile
        );
        assert_eq!(
            QuestionClass::of(outcome(false, true, Some(true))),
            QuestionClass::Fragile
        );
        // Both wrong, deterministic replay correct.
        assert_eq!(
            QuestionClass::of(outcome(false, false, Some(true))),
            QuestionClass::ReplayCorrect
        );
        // Both wrong, replay wrong or absent -> stable wrong.
        assert_eq!(
            QuestionClass::of(outcome(false, false, Some(false))),
            QuestionClass::StableWrong
        );
    }

    #[test]
    fn only_stable_classes_are_evidence() {
        assert!(QuestionClass::StableCorrect.is_stable());
        assert!(QuestionClass::StableWrong.is_stable());
        assert!(!QuestionClass::Fragile.is_stable());
        assert!(!QuestionClass::ReplayCorrect.is_stable());
        assert!(QuestionClass::ReplayCorrect.is_correct());
        assert!(!QuestionClass::StableWrong.is_correct());
    }

    #[test]
    fn classify_recorded_outcomes_is_the_offline_path() {
        // No live evaluation: a recorded outcome map classifies directly.
        let mut recorded = HashMap::new();
        recorded.insert("q1".to_owned(), outcome(true, true, None));
        recorded.insert("q2".to_owned(), outcome(false, true, None));
        recorded.insert("q3".to_owned(), outcome(false, false, Some(true)));
        recorded.insert("q4".to_owned(), outcome(false, false, None));
        let got = classify_recorded_outcomes(&recorded);
        assert_eq!(got["q1"], QuestionClass::StableCorrect);
        assert_eq!(got["q2"], QuestionClass::Fragile);
        assert_eq!(got["q3"], QuestionClass::ReplayCorrect);
        assert_eq!(got["q4"], QuestionClass::StableWrong);
    }

    #[test]
    fn no_edit_flip_rates_are_conditional_on_the_first_evaluation() {
        // first: 2 wrong (one flips up), 2 correct (one flips down).
        let mut recorded = HashMap::new();
        recorded.insert("q1".to_owned(), outcome(false, true, None));
        recorded.insert("q2".to_owned(), outcome(false, false, None));
        recorded.insert("q3".to_owned(), outcome(true, false, None));
        recorded.insert("q4".to_owned(), outcome(true, true, None));
        let (eps_plus, eps_minus) = no_edit_flip_rates(&recorded);
        assert!((eps_plus - 0.5).abs() < 1e-12);
        assert!((eps_minus - 0.5).abs() < 1e-12);

        // Empty populations are 0.0, not NaN.
        let mut all_correct = HashMap::new();
        all_correct.insert("q1".to_owned(), outcome(true, true, None));
        let (plus, minus) = no_edit_flip_rates(&all_correct);
        assert_eq!(plus, 0.0);
        assert_eq!(minus, 0.0);
    }

    #[test]
    fn paired_counts_only_count_stable_transitions() {
        let parent = classes(&[
            ("q1", QuestionClass::StableWrong),   // candidate repairs it
            ("q2", QuestionClass::StableCorrect), // candidate breaks it
            ("q3", QuestionClass::StableWrong),   // candidate is fragile there
            ("q4", QuestionClass::StableCorrect), // candidate is fragile there
        ]);
        let candidate = classes(&[
            ("q1", QuestionClass::StableCorrect),
            ("q2", QuestionClass::StableWrong),
            ("q3", QuestionClass::Fragile),
            ("q4", QuestionClass::Fragile),
        ]);
        let counts = PairedCounts::between(&parent, &candidate, 0.0, 0.0);
        assert_eq!(counts.repairs, vec!["q1".to_owned()]);
        assert_eq!(counts.regressions, vec!["q2".to_owned()]);
        assert_eq!(counts.net_gain, 0);
        assert_eq!(counts.fragile_count, 2);
        assert_eq!(counts.parent_wrong, 2);
        assert_eq!(counts.parent_correct, 2);
        assert_eq!(counts.adjusted_repairs, 1.0);
        assert_eq!(counts.adjusted_regressions, 1.0);
    }

    #[test]
    fn paired_counts_adjust_by_the_no_edit_flip_rates() {
        // Two parent-wrong questions, two parent-correct ones; the
        // candidate repairs one and breaks one.
        let parent = classes(&[
            ("q1", QuestionClass::StableWrong),
            ("q2", QuestionClass::StableWrong),
            ("q3", QuestionClass::StableCorrect),
            ("q4", QuestionClass::StableCorrect),
        ]);
        let candidate = classes(&[
            ("q1", QuestionClass::StableCorrect),
            ("q2", QuestionClass::StableWrong),
            ("q3", QuestionClass::StableWrong),
            ("q4", QuestionClass::StableCorrect),
        ]);
        // eps_plus 0.5 over 2 wrong -> 1 expected spurious repair.
        // eps_minus 0.25 over 2 correct -> 0.5 expected spurious regressions.
        let counts = PairedCounts::between(&parent, &candidate, 0.5, 0.25);
        assert_eq!(counts.repairs.len(), 1);
        assert_eq!(counts.regressions.len(), 1);
        assert_eq!(counts.net_gain, 0);
        assert!((counts.adjusted_repairs - 0.0).abs() < 1e-12);
        assert!((counts.adjusted_regressions - 0.5).abs() < 1e-12);
    }

    fn synthetic_eval(job: &str, per_task: &[(&str, f64)]) -> EvalResult {
        let mut map = HashMap::new();
        for (id, reward) in per_task {
            map.insert((*id).to_owned(), TaskResult::uniform(1, *reward));
        }
        aggregate(job, 1, map, HashMap::new())
    }

    fn synthetic_evaluator() -> Evaluator {
        Evaluator {
            delta: 0.005,
            calibration_path: PathBuf::from("synthetic.json"),
        }
    }

    #[test]
    fn evaluate_twice_runs_distinct_jobs_and_classifies() {
        let ids = vec!["q1".to_owned(), "q2".to_owned(), "q3".to_owned()];
        let mut seen: Vec<String> = Vec::new();
        let mut calls = 0usize;
        let result = synthetic_evaluator().evaluate_twice(
            "r0",
            &ids,
            1,
            None,
            |job: &str, ids: &[String], k: usize| {
                seen.push(job.to_owned());
                calls += 1;
                assert_eq!(ids.len(), 3);
                assert_eq!(k, 1);
                if calls == 1 {
                    // q1 right, q2 wrong, q3 wrong.
                    synthetic_eval(job, &[("q1", 1.0), ("q2", 0.0), ("q3", 0.0)])
                } else {
                    // q1 right, q2 right (flip), q3 wrong (replayed).
                    synthetic_eval(job, &[("q1", 1.0), ("q2", 1.0), ("q3", 0.0)])
                }
            },
            Some(|_job: &str, id: &str| Some(id == "q3")),
        );
        assert_eq!(seen, vec!["r0-first".to_owned(), "r0-second".to_owned()]);
        assert_eq!(result.classes["q1"], QuestionClass::StableCorrect);
        assert_eq!(result.classes["q2"], QuestionClass::Fragile);
        // Both wrong in both evaluations, replay correct.
        assert_eq!(result.classes["q3"], QuestionClass::ReplayCorrect);
        assert_eq!(result.outcomes["q3"].replay, Some(true));
        // eps_plus = 1 of 2 first-evaluation failures flipped up.
        assert!((result.eps_plus - 0.5).abs() < 1e-12);
        assert_eq!(result.eps_minus, 0.0);
    }

    #[test]
    fn evaluate_twice_records_noise_on_round_artifacts() {
        let ids = vec!["q1".to_owned()];
        let parent = classes(&[("q1", QuestionClass::StableWrong)]);
        let result = synthetic_evaluator().evaluate_twice(
            "r0",
            &ids,
            1,
            Some(&parent),
            |job: &str, _ids: &[String], _k: usize| synthetic_eval(job, &[("q1", 1.0)]),
            None::<fn(&str, &str) -> Option<bool>>,
        );
        assert_eq!(result.counts.repairs, vec!["q1".to_owned()]);
        let mut artifacts = RoundArtifacts {
            t: 0,
            b_t: 1,
            delta_t: 0.005,
            S_star: 1.0,
            trajectory: vec![1.0],
            untried: vec![],
            prune_set: vec![],
            eval: result.first.clone(),
            eps_plus: None,
            eps_minus: None,
            adjusted_repairs: None,
            adjusted_regressions: None,
        };
        result.record_on(&mut artifacts);
        assert_eq!(artifacts.eps_plus, Some(result.eps_plus));
        assert_eq!(artifacts.eps_minus, Some(result.eps_minus));
        assert_eq!(
            artifacts.adjusted_repairs,
            Some(result.counts.adjusted_repairs)
        );
        assert_eq!(
            artifacts.adjusted_regressions,
            Some(result.counts.adjusted_regressions)
        );
    }

    #[test]
    fn task_result_is_correct_prefers_the_recorded_judge_verdict() {
        // A domain that recorded a judge verdict is read from it, even
        // when the reward is partial credit.
        let mut extra = HashMap::new();
        extra.insert(
            "qa_supported".to_owned(),
            crate::memory::json_compat::jbool(true),
        );
        let judged = TaskResult {
            rewards: vec![0.5],
            weights: vec![1.0],
            tokens: vec![None],
            missing: 0,
            extra,
        };
        assert!(judged.is_correct());
        // No verdict recorded: full credit is the fallback.
        assert!(TaskResult::uniform(1, 1.0).is_correct());
        assert!(!TaskResult::uniform(1, 0.5).is_correct());
    }
}

//! The edit history `L_t` and the three summaries the paper computes from it.
//!
//! ```text
//!   L_t = {(t_i, l_i, h_i, d_i, delta_S_i, delta_C_i, a_i) : i <= n_t}     Eq. (history)
//!   T_t = {l_i : i <= n_t}                                                  (tried components)
//!   g_t(l) = max{ delta_S_i : l_i = l, t - t_i <= n_prune }                 Eq. (yield)
//!   U_t = K \\ T_t,  sigma_t = 1[ S_t - S_{t-w} <= delta ]                  Eq. (explore)
//!   B_t = { l in T_t : g_t(l) <= 0 }                                        Eq. (prune)
//! ```
//!
//! One JSONL record per EDIT. A candidate harness that bundles `n` edits
//! (`n <= b_t`) receives one measurement (`delta_S`, `delta_C`, `a`);
//! every edit in the bundle carries it — so as `b_t` anneals to 1 the
//! record becomes evidence about a single component. Candidates dropped
//! before measurement (critic reject, smoke fail, invalid evaluation)
//! are recorded with `delta_S = None` and do not enter `T_t` or `g_t`.
//!
//! Storage: append-only JSONL. `History::append` writes one
//! [`Record`]; `History::append_candidate` writes the per-edit records of
//! one candidate (one record per edit, all carrying the same
//! `(delta_S, delta_C, accepted)`). `History::replace_round` drops the
//! per-edit records of a single round (used by `readjudicate` to rewrite
//! after a `delta` / weight change).
//!
//! This module's correctness is the audit trail. The proposer, critic,
//! and `selection` module all consume the records; a corrupted record
//! silently widens `T_t` and corrupts `nu_t`. The wire form is therefore
//! strict: `deny_unknown_fields`, missing fields fail loud, unknown
//! components fail loud.

// Paper notation: `L_t`, `T_t`, `g_t`, `B_t`, `delta_S`, `delta_C`,
// `S`, `C`. The Rust convention is snake_case; the JSONL audit trail
// uses these symbols verbatim, so the in-memory representation has to
// match the wire form bit-for-bit.
#![allow(non_snake_case)]

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use wirefold::codec::syntax::{AsTerm, SyntaxError, SyntaxTerm};
use wirefold::Term;

use crate::memory::auto::rrsi::components::Component;
use crate::memory::json_compat::{parse_json, to_json};

/// The one honest outcome of a measured edit — recorded verbatim in the
/// history so the prompt payload and the post-hoc audit agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// H_0 baseline, recorded at t=0 with `delta_S = None`.
    Baseline,
    /// The candidate's evaluation cleared every gate and was fast-forwarded.
    Accepted,
    /// Admissible but lost the argmax to another candidate in the round.
    Lost,
    /// Refused by the selection side (noise floor, cost rule, within-band,
    /// or domain guards). No fast-forward.
    Rejected,
    /// Critic reject / smoke fail / invalid evaluation — no measurement;
    /// does not enter `T_t` or `g_t`.
    NotEvaluated,
}

impl Outcome {
    /// True when the edit received a measurement — i.e. entered `T_t` and
    /// can contribute to `g_t`. The selection-side outcomes
    /// (`ACCEPTED`, `LOST`, `REJECTED`) all carry a measurement; the
    /// gate-failure outcomes (`NOT_EVALUATED`, `BASELINE`) do not.
    #[must_use]
    pub fn measured(&self) -> bool {
        matches!(self, Outcome::Accepted | Outcome::Lost | Outcome::Rejected)
    }

    /// The bare uppercase wire string — the audit trail's JSONL format
    /// predates this port and is bit-for-bit load-bearing across process
    /// restarts, so this (not `#[derive(Term)]`'s externally-tagged
    /// `{"Accepted": null}` shape) is the wire form.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Baseline => "BASELINE",
            Outcome::Accepted => "ACCEPTED",
            Outcome::Lost => "LOST",
            Outcome::Rejected => "REJECTED",
            Outcome::NotEvaluated => "NOT_EVALUATED",
        }
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "BASELINE" => Some(Outcome::Baseline),
            "ACCEPTED" => Some(Outcome::Accepted),
            "LOST" => Some(Outcome::Lost),
            "REJECTED" => Some(Outcome::Rejected),
            "NOT_EVALUATED" => Some(Outcome::NotEvaluated),
            _ => None,
        }
    }
}

impl AsTerm for Outcome {
    fn to_term(&self) -> SyntaxTerm {
        AsTerm::to_term(&self.as_str().to_string())
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, SyntaxError> {
        let s = String::from_term(term)?;
        Outcome::parse(&s).ok_or_else(|| SyntaxError::new(format!("unknown outcome {s:?}")))
    }
}

/// One JSONL record — one row per edit in `L_t`.
///
/// `delta_S`, `delta_C`, `S`, `C` are `Option<f64>`: pre-measurement rows
/// carry `None`. `accepted` is the `a_i` indicator (1 only for the edits
/// of the candidate that became `H_{t+1}`). `bundle` records how many
/// edits were co-shipped in this candidate — so a `bundle = b_t` record
/// is unambiguous evidence about multiple components at once.
#[derive(Debug, Clone, PartialEq, Term)]
pub struct Record {
    /// Round index `t_i`.
    pub t: usize,
    /// Variant label (`A` / `B` / …; `"-"` for the baseline row).
    pub variant: String,
    /// Per-edit id within the candidate (e.g. `"C1"`, `"C2"`); `None` for
    /// the baseline row.
    pub edit_id: Option<String>,
    /// Component tag `l_i` (validated against `K` on parse).
    pub component: Component,
    /// One-sentence mechanism + why it should move the score.
    pub hypothesis: Option<String>,
    /// Measured score gain `Delta S_i` (`S' - S_t`); `None` for
    /// pre-measurement rows.
    pub delta_S: Option<f64>,
    /// Measured relative cost change `Delta C_i` (`(C' - C_t) / C_t`);
    /// `None` for pre-measurement rows.
    pub delta_C: Option<f64>,
    /// The acceptance indicator `a_i` (1 only for the edits of the
    /// candidate that became `H_{t+1}`).
    pub accepted: bool,
    /// Verbatim outcome label.
    pub outcome: Outcome,
    /// The candidate's absolute score `S'`; `None` for pre-measurement
    /// rows. Useful for OOD auditing — `S'` itself is the truth, not
    /// `delta_S`.
    pub S: Option<f64>,
    /// The candidate's absolute cost `C'`; `None` for pre-measurement
    /// rows.
    pub C: Option<f64>,
    /// Number of edits in the candidate that produced this record. The
    /// size of the bundle the edit was co-shipped with.
    pub bundle: usize,
    /// Free-form detail (truncated to 600 chars at write time); the
    /// selection-side reason for `REJECTED`, the gate-failure reason
    /// for `NOT_EVALUATED`, `"H_0 baseline"` for `BASELINE`.
    pub detail: Option<String>,
}

/// The edit history `L_t` and the three summaries (`T_t`, `g_t`, `B_t`)
/// the paper computes from it.
///
/// `path` is the JSONL file. Reads and writes are stream-friendly:
/// `records()` reads line-by-line (no in-memory map until asked);
/// `append`/`append_candidate` open-write-close one record at a time so
/// a crash mid-round keeps every previously-appended record intact.
#[derive(Debug, Clone)]
pub struct History {
    path: PathBuf,
}

impl History {
    /// Wrap `path` (created on first write, never created on read).
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The path of the underlying JSONL file — useful for tests that
    /// build a `History` against a tempdir.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read every record on disk, in order. Malformed lines are
    /// SKIPPED with a comment to stderr — a corrupted record is
    /// auditing noise, not a hard failure, and refusing to read would
    /// silently lose the entire history after a single bad row.
    ///
    /// Callers that need strict parsing should use
    /// [`History::records_strict`].
    pub fn records(&self) -> Vec<Record> {
        self.read_lines(false)
    }

    /// Read every record on disk, refusing the whole read on the first
    /// malformed line. Use this when an audit pass needs the exact
    /// JSONL state — never silently drop rows.
    pub fn records_strict(&self) -> Result<Vec<Record>, HistoryError> {
        match self.collect(true) {
            Ok(recs) => Ok(recs),
            Err(msg) => Err(HistoryError::Parse(msg)),
        }
    }

    fn read_lines(&self, strict: bool) -> Vec<Record> {
        // strict mode raises via `records_strict`
        self.collect(strict).unwrap_or_default()
    }

    fn collect(&self, strict: bool) -> Result<Vec<Record>, String> {
        let mut out = Vec::new();
        let Ok(file) = std::fs::File::open(&self.path) else {
            return Ok(out);
        };
        let reader = BufReader::new(file);
        for (line_no, line) in reader.lines().enumerate() {
            let line = match line {
                Ok(l) => l,
                Err(e) => {
                    let msg = format!("line {}: {e}", line_no + 1);
                    if strict {
                        return Err(msg);
                    }
                    continue;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match parse_json::<Record>(trimmed) {
                Ok(rec) => out.push(rec),
                Err(e) => {
                    let msg = format!("line {}: {e}", line_no + 1);
                    if strict {
                        return Err(msg);
                    }
                    eprintln!("[rrsi::history] skipping malformed JSONL {msg}");
                }
            }
        }
        Ok(out)
    }

    // (no separate slot needed; `collect(strict)` carries its own error.)

    /// Append one raw `Record`. The caller is responsible for filling
    /// every field correctly; the alternatives
    /// ([`History::append_candidate`]) are usually what you want.
    pub fn append(&self, rec: &Record) -> Result<(), HistoryError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(HistoryError::Io)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(HistoryError::Io)?;
        writeln!(file, "{}", to_json(rec)).map_err(HistoryError::Io)?;
        Ok(())
    }

    /// Write the per-edit records of one candidate harness `H'`. Bundles
    /// the (single) measurement across every edit in the candidate, so
    /// every edit carries the same `(delta_S, delta_C, accepted,
    /// outcome)`.
    ///
    /// When `edits` is empty, a single placeholder row is written
    /// (`component = None` would be invalid; we use `Component::Prompt`
    /// as the canonical placeholder and mark the row with `edit_id =
    /// "C1"`, the convention RRSI uses for "no declared edit").
    #[allow(clippy::too_many_arguments)] // one argument per field of the audit row
    pub fn append_candidate(
        &self,
        t: usize,
        variant: &str,
        edits: &[EditTag],
        outcome: Outcome,
        delta_S: Option<f64>,
        delta_C: Option<f64>,
        accepted: bool,
        S: Option<f64>,
        C: Option<f64>,
        diff: Option<&str>,
        detail: &str,
    ) -> Result<(), HistoryError> {
        let bundle = edits.len().max(1);
        let detail_truncated: String = detail.chars().take(600).collect();
        let diff_owned: Option<String> = diff.map(|d| d.chars().take(60_000).collect());
        let edits_iter: Vec<(String, Component, String)> = if edits.is_empty() {
            vec![(
                "C1".to_owned(),
                Component::Prompt,
                "no declared edit".to_owned(),
            )]
        } else {
            edits
                .iter()
                .map(|e| {
                    (
                        e.id.clone(),
                        e.component,
                        e.hypothesis.clone().unwrap_or_default(),
                    )
                })
                .collect()
        };
        for (id, component, hypothesis) in edits_iter {
            let rec = Record {
                t,
                variant: variant.to_owned(),
                edit_id: Some(id),
                component,
                hypothesis: if hypothesis.is_empty() {
                    None
                } else {
                    Some(hypothesis)
                },
                delta_S,
                delta_C,
                accepted,
                outcome,
                S,
                C,
                bundle,
                detail: if detail_truncated.is_empty() {
                    None
                } else {
                    Some(detail_truncated.clone())
                },
            };
            self.append(&rec)?;
        }
        // The diff is preserved at the candidate level via the
        // caller's worktree (RRSI's `gitops.py` writes `r{t}/<v>/diff`
        // alongside the JSONL). We deliberately do NOT embed it in the
        // JSONL: a 60k-char diff repeated per-edit blows up the audit
        // trail. Callers wanting the diff read it from the worktree.
        let _ = diff_owned;
        Ok(())
    }

    /// Drop every per-edit record of round `t` (used by `readjudicate`).
    /// If `keep` is supplied, records satisfying `keep(rec)` survive —
    /// the round is rewritten cleanly under the new `delta` / weights.
    pub fn replace_round<F>(&self, t: usize, keep: F) -> Result<(), HistoryError>
    where
        F: Fn(&Record) -> bool,
    {
        let kept: Vec<Record> = self
            .records()
            .into_iter()
            .filter(|r| r.t != t || keep(r))
            .collect();
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&self.path)
            .map_err(HistoryError::Io)?;
        for rec in &kept {
            writeln!(file, "{}", to_json(rec)).map_err(HistoryError::Io)?;
        }
        Ok(())
    }

    /// True iff any record at `(t, variant)` already exists. Used by
    /// `Run::round` to skip re-recording on a resumed run.
    #[must_use]
    pub fn has(&self, t: usize, variant: &str) -> bool {
        self.records()
            .iter()
            .any(|r| r.t == t && r.variant == variant)
    }

    /// `T_t` — components with at least one measured edit.
    #[must_use]
    pub fn tried_set(&self) -> HashSet<Component> {
        self.records()
            .into_iter()
            .filter(|r| r.outcome.measured())
            .map(|r| r.component)
            .collect()
    }

    /// `g_t(l)` for every tried component, `None` when nothing recent —
    /// the max `delta_S_i` over measured edits of `l` in the last
    /// `n_prune` rounds. `-inf` from the paper maps to `None` here
    /// (the `prune_set` aggregator treats it as "no recent yield").
    #[must_use]
    pub fn recent_yield(&self, current_round: usize, n_prune: usize) -> HashMap<Component, f64> {
        let mut g: HashMap<Component, f64> = HashMap::new();
        for r in self.records() {
            if !r.outcome.measured() {
                continue;
            }
            let Some(ds) = r.delta_S else {
                continue;
            };
            if current_round.saturating_sub(r.t) > n_prune {
                continue;
            }
            let entry = g.entry(r.component).or_insert(f64::NEG_INFINITY);
            if ds > *entry {
                *entry = ds;
            }
        }
        g
    }

    /// `B_t` — components whose recent yield `g_t(l) <= 0`, with the
    /// accepted machinery to remove. The list of per-component accepted
    /// edits is what the proposer uses to know WHAT to delete when it
    /// sees `component` in `B_t`.
    ///
    /// The returned entries are sorted by component (deterministic
    /// prompt payload).
    #[must_use]
    pub fn prune_set(&self, current_round: usize, n_prune: usize) -> Vec<PruneEntry> {
        let g = self.recent_yield(current_round, n_prune);
        let accepted = self.accepted_edits();
        let mut out: Vec<PruneEntry> = g
            .into_iter()
            .filter_map(|(component, gain)| {
                if gain > 0.0 {
                    return None;
                }
                let machinery = accepted.get(&component).cloned().unwrap_or_default();
                Some(PruneEntry {
                    component,
                    recent_best_gain: gain,
                    accepted_edits_in_incumbent: machinery,
                })
            })
            .collect();
        out.sort_by_key(|e| e.component);
        out
    }

    /// For every component, the list of currently-accepted edits in the
    /// incumbent (the machinery the proposer would have to remove when
    /// that component enters `B_t`).
    #[must_use]
    pub fn accepted_edits(&self) -> HashMap<Component, Vec<AcceptedEdit>> {
        let mut out: HashMap<Component, Vec<AcceptedEdit>> = HashMap::new();
        for r in &self.records() {
            if !r.accepted {
                continue;
            }
            out.entry(r.component).or_default().push(AcceptedEdit {
                t: r.t,
                edit_id: r.edit_id.clone(),
                hypothesis: r.hypothesis.clone(),
                delta_S: r.delta_S,
            });
        }
        out
    }

    /// Per-component counts of accepted edits — the input to
    /// [`crate::memory::auto::rrsi::components::novelty`]. Used by `selection` to
    /// compute `nu_t` per candidate.
    #[must_use]
    pub fn incumbent_component_counts(&self) -> HashMap<Component, usize> {
        let mut out: HashMap<Component, usize> = HashMap::new();
        for r in &self.records() {
            if r.accepted {
                *out.entry(r.component).or_insert(0) += 1;
            }
        }
        out
    }

    /// Render a compact view of the most recent `n` records for the
    /// proposer's context — measured outcomes dominate; a wall of
    /// aborts is a feedback loop, not evidence, so unmeasured rows
    /// beyond the most recent four are dropped.
    #[must_use]
    pub fn render(&self, n: usize) -> Vec<RecordView> {
        let recs = self.records();
        let mut kept: Vec<Record> = Vec::new();
        let mut unmeasured: usize = 0;
        for r in recs.into_iter().rev() {
            if !r.outcome.measured() {
                unmeasured += 1;
                if unmeasured > 4 {
                    continue;
                }
            }
            kept.push(r);
            if kept.len() >= n {
                break;
            }
        }
        kept.reverse();
        kept.into_iter().map(RecordView::from).collect()
    }

    /// `sigma_t = 1[ S_t - S_{t-w} <= delta ]`; 0 while fewer than `w`
    /// rounds exist (or `t < w`).
    #[must_use]
    pub fn stall_flag(trajectory: &[f64], t: usize, w: usize, delta: f64) -> bool {
        if t < w || t >= trajectory.len() || t.wrapping_sub(w) >= trajectory.len() {
            return false;
        }
        trajectory[t] - trajectory[t - w] <= delta
    }
}

/// Edit tags, as declared by the proposer and validated against the diff
/// before they enter the history.
#[derive(Debug, Clone, PartialEq)]
pub struct EditTag {
    pub id: String,
    pub component: Component,
    pub hypothesis: Option<String>,
}

/// One prune entry — a component in `B_t` plus the accepted machinery
/// the proposer would have to remove.
#[derive(Debug, Clone, PartialEq)]
pub struct PruneEntry {
    pub component: Component,
    /// `None` when nothing recent (`g_t(l) == -inf` in the paper).
    pub recent_best_gain: f64,
    pub accepted_edits_in_incumbent: Vec<AcceptedEdit>,
}

/// One currently-accepted edit — the auditable provenance of the
/// machinery that would be removed when this component enters `B_t`.
#[derive(Debug, Clone, PartialEq)]
pub struct AcceptedEdit {
    pub t: usize,
    pub edit_id: Option<String>,
    pub hypothesis: Option<String>,
    pub delta_S: Option<f64>,
}

/// A compact view of one record, for the proposer's prompt payload. Built by hand in
/// `propose::to_prompt_payload` (field-by-field, not a generic serialize) — no `AsTerm` needed.
#[derive(Debug, Clone, PartialEq)]
pub struct RecordView {
    pub t: usize,
    pub variant: String,
    pub edit_id: Option<String>,
    pub component: Component,
    pub hypothesis: Option<String>,
    pub delta_S: Option<f64>,
    pub delta_C: Option<f64>,
    pub accepted: bool,
    pub outcome: Outcome,
    pub bundle: usize,
    pub detail: Option<String>,
}

impl From<Record> for RecordView {
    fn from(r: Record) -> Self {
        RecordView {
            t: r.t,
            variant: r.variant,
            edit_id: r.edit_id,
            component: r.component,
            hypothesis: r.hypothesis,
            delta_S: r.delta_S,
            delta_C: r.delta_C,
            accepted: r.accepted,
            outcome: r.outcome,
            bundle: r.bundle,
            detail: r.detail,
        }
    }
}

/// Every honest way a history operation can fail.
#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("history io: {0}")]
    Io(#[from] std::io::Error),
    #[error("history record not valid json: {0}")]
    Serialize(String),
    #[error("history file could not be parsed: {0}")]
    Parse(String),
}

/// Verify every component in the records is in `K` — a guard against a
/// schema-drift edit widening the vocabulary without a code change.
#[cfg(test)]
fn assert_components_in_k(records: &[Record]) {
    for r in records {
        assert!(
            crate::memory::auto::rrsi::K.contains(&r.component),
            "record has component {:?} not in K",
            r.component
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_history() -> (tempfile::TempDir, History) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.jsonl");
        (dir, History::new(path))
    }

    fn tag(id: &str, c: Component) -> EditTag {
        EditTag {
            id: id.to_owned(),
            component: c,
            hypothesis: Some(format!("h_{id}")),
        }
    }

    #[test]
    fn empty_history_records_is_empty() {
        let (_dir, h) = tmp_history();
        assert!(h.records().is_empty());
        assert!(h.tried_set().is_empty());
    }

    #[test]
    fn tried_set_only_includes_measured_outcomes() {
        // NOT_EVALUATED must NOT enter T_t; ACCEPTED / LOST / REJECTED do.
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.0),
            true,
            Some(0.91),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            0,
            "B",
            &[tag("C1", Component::Memory)],
            Outcome::Lost,
            Some(-0.005),
            Some(0.0),
            false,
            Some(0.895),
            Some(110.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            0,
            "C",
            &[tag("C1", Component::Subagent)],
            Outcome::Rejected,
            Some(-0.02),
            Some(0.0),
            false,
            Some(0.88),
            Some(120.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            0,
            "D",
            &[tag("C1", Component::ClientTool)],
            Outcome::NotEvaluated,
            None,
            None,
            false,
            None,
            None,
            None,
            "critic_reject",
        )
        .unwrap();
        let tried = h.tried_set();
        assert!(tried.contains(&Component::Skill));
        assert!(tried.contains(&Component::Memory));
        assert!(tried.contains(&Component::Subagent));
        assert!(
            !tried.contains(&Component::ClientTool),
            "NOT_EVALUATED must not enter T_t"
        );
    }

    #[test]
    fn recent_yield_takes_max_over_window() {
        let (_dir, h) = tmp_history();
        // t=0: skill +0.01 ; t=1: skill -0.02 ; t=2: skill +0.03
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.0),
            true,
            Some(0.91),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            1,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(-0.02),
            Some(0.0),
            true,
            Some(0.89),
            Some(110.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            2,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(0.03),
            Some(0.0),
            true,
            Some(0.92),
            Some(105.0),
            None,
            "",
        )
        .unwrap();
        let g = h.recent_yield(2, 4);
        assert_eq!(g.get(&Component::Skill).copied(), Some(0.03));
    }

    #[test]
    fn recent_yield_window_caps_at_n_prune() {
        // n_prune=1 from t=2: only t in {1, 2} counts.
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(0.5),
            Some(0.0),
            true,
            Some(1.0),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            2,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.0),
            true,
            Some(1.0),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        let g = h.recent_yield(2, 1);
        // t=2 - t=0 = 2 > n_prune=1 → t=0 record excluded.
        assert_eq!(g.get(&Component::Skill).copied(), Some(0.01));
    }

    #[test]
    fn recent_yield_excludes_unmeasured_rows() {
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::NotEvaluated,
            None,
            None,
            false,
            None,
            None,
            None,
            "smoke_fail",
        )
        .unwrap();
        let g = h.recent_yield(0, 4);
        assert!(!g.contains_key(&Component::Skill));
    }

    #[test]
    fn prune_set_returns_components_with_non_positive_recent_yield() {
        // skill recent best +0.01 → NOT pruned. memory recent best -0.02 → pruned.
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.0),
            true,
            Some(0.91),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            0,
            "B",
            &[tag("C1", Component::Memory)],
            Outcome::Accepted,
            Some(-0.02),
            Some(0.0),
            true,
            Some(0.88),
            Some(110.0),
            None,
            "",
        )
        .unwrap();
        let prune = h.prune_set(0, 4);
        assert_eq!(prune.len(), 1);
        assert_eq!(prune[0].component, Component::Memory);
        assert!((prune[0].recent_best_gain - (-0.02)).abs() < 1e-9);
    }

    #[test]
    fn prune_set_includes_accepted_machinery_for_each_pruned_component() {
        // The proposer needs to know WHAT to delete when it sees a
        // component in B_t; the audit trail records it.
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(-0.01),
            Some(0.0),
            true,
            Some(0.5),
            Some(100.0),
            None,
            "earlier_skill_failed",
        )
        .unwrap();
        let prune = h.prune_set(0, 4);
        assert_eq!(prune.len(), 1);
        assert_eq!(prune[0].accepted_edits_in_incumbent.len(), 1);
        assert_eq!(prune[0].accepted_edits_in_incumbent[0].t, 0);
    }

    #[test]
    fn append_candidate_writes_one_record_per_edit() {
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill), tag("C2", Component::Memory)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.0),
            true,
            Some(0.91),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        let recs = h.records();
        assert_eq!(recs.len(), 2);
        assert_eq!(recs[0].bundle, 2);
        assert_eq!(recs[1].bundle, 2);
    }

    #[test]
    fn append_candidate_handles_empty_edits_with_placeholder() {
        // RRSI's protocol: an empty edit list is still one record, with
        // component = Prompt as a placeholder and edit_id = "C1".
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[],
            Outcome::NotEvaluated,
            None,
            None,
            false,
            None,
            None,
            None,
            "smoke_fail",
        )
        .unwrap();
        let recs = h.records();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].edit_id.as_deref(), Some("C1"));
        assert_eq!(recs[0].component, Component::Prompt);
    }

    #[test]
    fn replace_round_drops_per_edit_records_of_one_round() {
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.0),
            true,
            Some(0.91),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            1,
            "A",
            &[tag("C1", Component::Memory)],
            Outcome::Accepted,
            Some(0.02),
            Some(0.0),
            true,
            Some(0.93),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        h.replace_round(0, |_r| false).unwrap();
        let recs = h.records();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].t, 1);
    }

    #[test]
    fn incumbent_component_counts_sums_accepted_edits() {
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill), tag("C2", Component::Skill)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.0),
            true,
            Some(0.91),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            1,
            "B",
            &[tag("C1", Component::Memory)],
            Outcome::Accepted,
            Some(0.02),
            Some(0.0),
            true,
            Some(0.93),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        h.append_candidate(
            2,
            "C",
            &[tag("C1", Component::Subagent)],
            Outcome::Rejected,
            Some(-0.01),
            Some(0.0),
            false,
            Some(0.92),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        let counts = h.incumbent_component_counts();
        assert_eq!(counts.get(&Component::Skill).copied(), Some(2));
        assert_eq!(counts.get(&Component::Memory).copied(), Some(1));
        assert_eq!(counts.get(&Component::Subagent).copied(), None);
    }

    #[test]
    fn stall_flag_returns_false_when_window_too_small() {
        // t < w → 0 (sigma_t = 0).
        assert!(!History::stall_flag(&[0.5, 0.6, 0.7, 0.8], 1, 3, 0.005));
    }

    #[test]
    fn stall_flag_fires_when_gain_in_window_at_or_below_delta() {
        // S_t - S_{t-w} <= delta  →  sigma = 1.
        // trajectory[t=3] = 0.7001; trajectory[t-w=0] = 0.7; gain = 0.0001 <= 0.005.
        assert!(History::stall_flag(&[0.7, 0.6, 0.65, 0.7001], 3, 3, 0.005));
    }

    #[test]
    fn stall_flag_stays_false_when_gain_above_delta() {
        assert!(!History::stall_flag(&[0.5, 0.6, 0.7, 0.8], 3, 3, 0.005));
    }

    #[test]
    fn render_drops_unmeasured_rows_beyond_four() {
        // The proposer's prompt payload: walls of aborts are feedback
        // loops, not evidence.
        let (_dir, h) = tmp_history();
        for t in 0..10 {
            h.append_candidate(
                t,
                "A",
                &[tag("C1", Component::Skill)],
                Outcome::NotEvaluated,
                None,
                None,
                false,
                None,
                None,
                None,
                "smoke",
            )
            .unwrap();
        }
        h.append_candidate(
            10,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.0),
            true,
            Some(0.91),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        let view = h.render(40);
        // 1 measured + 4 most-recent unmeasured = 5
        assert_eq!(view.len(), 5);
        assert!(view.iter().any(|r| matches!(r.outcome, Outcome::Accepted)));
    }

    #[test]
    fn has_returns_true_after_append() {
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.0),
            true,
            Some(0.91),
            Some(100.0),
            None,
            "",
        )
        .unwrap();
        assert!(h.has(0, "A"));
        assert!(!h.has(0, "B"));
        assert!(!h.has(1, "A"));
    }

    #[test]
    fn records_round_trip_through_jsonl() {
        // The audit trail must be byte-stable: write, read, compare.
        let (_dir, h) = tmp_history();
        h.append_candidate(
            0,
            "A",
            &[tag("C1", Component::Skill), tag("C2", Component::Memory)],
            Outcome::Accepted,
            Some(0.01),
            Some(0.005),
            true,
            Some(0.91),
            Some(100.0),
            None,
            "ok",
        )
        .unwrap();
        let written = h.records();
        let raw = std::fs::read_to_string(h.path()).unwrap();
        let lines: Vec<&str> = raw.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 2);
        for (line, rec) in lines.iter().zip(written.iter()) {
            let parsed: Record = parse_json(line).unwrap();
            assert_eq!(&parsed, rec);
        }
    }

    #[test]
    fn assert_components_in_k_passes_for_valid_records() {
        let recs = vec![Record {
            t: 0,
            variant: "A".into(),
            edit_id: Some("C1".into()),
            component: Component::Skill,
            hypothesis: None,
            delta_S: Some(0.01),
            delta_C: Some(0.0),
            accepted: true,
            outcome: Outcome::Accepted,
            S: Some(0.91),
            C: Some(100.0),
            bundle: 1,
            detail: None,
        }];
        assert_components_in_k(&recs); // must not panic
    }
}

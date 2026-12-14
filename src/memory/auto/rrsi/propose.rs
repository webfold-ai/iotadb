//! The regularized proposer `P_reg(. | H_t, F_t, L_t, b_t, E_t)` of
//! Algorithm 1 (`rrsi/propose.py`).
//!
//! The proposer is the part of RRSI this port does NOT instantiate as
//! an agent — that work is done by an LLM (Claude Opus 4.8 in RRSI's
//! own runs; the LLM is an external mechanism, not part of the search
//! loop's correctness). What this module owns:
//!
//! - The strict-JSON action protocol — the [`EditBuilder`] is the
//!   Rust-side representation of an `edit_file` / `done` reply.
//!   Every edit is tagged with `(component, hypothesis, diff)`; the
//!   tag is validated against [`crate::memory::auto::rrsi::components::K`] before
//!   the candidate is admitted.
//! - The `(round, budget)` → [`ProposeOutcome`] workflow — what the
//!   proposer hands back to the selection side after the LLM emits
//!   `done()`.
//! - The [`ProposeContext`] — the bundle `(F_t, L_t, b_t, E_t, B_t)`
//!   the LLM receives as its prompt payload. This is the part of
//!   the protocol this crate defines; the LLM is the part it does
//!   not.
//!
//! What this module does NOT own:
//! - The git plumbing (worktree, branch, commit, fast-forward) —
//   RRSI's `gitops.py` is a separate module outside this crate.
//! - The LLM call itself — the caller is responsible for driving the
//!   action protocol through whichever model they choose.
//! - The trajectory rendering (`rrsi/render.py`) — domain-specific,
//!   lives in the `Domain` adapter.

// Paper notation: `b_t`, `S_star`. The Rust convention is
// snake_case; the proposer prompt payload uses these symbols
// verbatim so an LLM fine-tuned on RRSI's prompt format sees the
// same field names.
#![allow(non_snake_case)]

use std::collections::HashSet;

use wirefold::codec::syntax::{AsTerm, SyntaxError, SyntaxTerm};
use wirefold::Term;

use crate::memory::auto::rrsi::components::{Component, K};
use crate::memory::auto::rrsi::history::{EditTag, PruneEntry, RecordView};
use crate::memory::json_compat::{
    jarr, jnum, jobj, jopt, jstr, opt_from_term, opt_to_term, parse_json, TermExt, Value,
};

/// The bundle the proposer hands to the LLM. Mirrors `rrsi.propose`:
/// `F_t` (analyst report), `L_t` (rendered history), `b_t` (annealed
/// edit budget), `E_t` (exploration directives — stall flag + untried
/// components + reserved slots), `B_t` (prune set). The LLM never sees
/// the search loop's internals; this is the only shape it has.
///
/// `analyst_summary` is a free-form string the [`crate::memory::auto::rrsi::evaluate`]
/// phase produced (the digests of the worst trials of the lowest-scoring
/// tasks and the best trial of the highest-scoring ones — RRSI's
/// `build_traces`). `b_t` is the annealed L0 budget. `reserved_slots` is
/// the number of `m_draft` candidate slots reserved for exploratory
/// edits this round (only when the stall flag fired). `untried` is the
/// list of `K` components never exercised yet.
#[derive(Debug, Clone, PartialEq)]
pub struct ProposeContext {
    pub t: usize,
    pub b_t: usize,
    pub reserved_slots: usize,
    pub untried: Vec<Component>,
    pub analyst_summary: String,
    pub history: Vec<RecordView>,
    pub prune_set: Vec<PruneEntry>,
    pub delta: f64,
    pub S_star: f64,
}

impl ProposeContext {
    /// Build the prompt-side JSON payload — what the LLM sees. The
    /// shape is deterministic: same context, same JSON bytes (BTreeMap
    /// ordering, compact form). Auditable.
    #[must_use]
    pub fn to_prompt_payload(&self) -> String {
        let history = jarr(
            self.history
                .iter()
                .map(|r| {
                    jobj(vec![
                        ("t", jnum(r.t)),
                        ("variant", jstr(&r.variant)),
                        ("edit_id", jopt(r.edit_id.as_deref().map(jstr))),
                        ("component", jstr(r.component.as_str())),
                        ("hypothesis", jopt(r.hypothesis.as_deref().map(jstr))),
                        ("delta_S", jopt(r.delta_S.map(jnum))),
                        ("delta_C", jopt(r.delta_C.map(jnum))),
                        ("accepted", crate::memory::json_compat::jbool(r.accepted)),
                        ("outcome", jstr(r.outcome.as_str())),
                        ("bundle", jnum(r.bundle)),
                        ("detail", jopt(r.detail.as_deref().map(jstr))),
                    ])
                })
                .collect(),
        );
        let prune_set = jarr(
            self.prune_set
                .iter()
                .map(|p| {
                    let accepted_edits = jarr(
                        p.accepted_edits_in_incumbent
                            .iter()
                            .map(|e| {
                                jobj(vec![
                                    ("t", jnum(e.t)),
                                    ("edit_id", jopt(e.edit_id.as_deref().map(jstr))),
                                    ("hypothesis", jopt(e.hypothesis.as_deref().map(jstr))),
                                    ("delta_S", jopt(e.delta_S.map(jnum))),
                                ])
                            })
                            .collect(),
                    );
                    jobj(vec![
                        ("component", jstr(p.component.as_str())),
                        ("recent_best_gain", jnum(p.recent_best_gain)),
                        ("accepted_edits", accepted_edits),
                    ])
                })
                .collect(),
        );
        let payload = jobj(vec![
            ("t", jnum(self.t)),
            ("b_t", jnum(self.b_t)),
            ("reserved_slots", jnum(self.reserved_slots)),
            (
                "untried",
                jarr(self.untried.iter().map(|c| jstr(c.as_str())).collect()),
            ),
            ("analyst_summary", jstr(&self.analyst_summary)),
            ("delta", jnum(self.delta)),
            ("S_star", jnum(self.S_star)),
            ("history", history),
            ("prune_set", prune_set),
            // components vocabulary — the proposer is told "edit `component`
            // from this list".
            (
                "components",
                jarr(K.iter().map(|c| jstr(c.as_str())).collect()),
            ),
        ]);
        crate::memory::json_compat::to_json(&payload)
    }
}

/// One edit declared by the proposer in its `done(edits=[...])` reply.
/// Validated against [`K`] before it enters the [`Candidate`].
#[derive(Debug, Clone, PartialEq)]
pub struct DeclaredEdit {
    /// Per-edit id within the candidate (e.g. `"C1"`, `"C2"`).
    pub id: String,
    /// Component tag — validated against `K`.
    pub component: Component,
    /// One-sentence mechanism + why it should move the score.
    pub hypothesis: String,
    /// Failure mode / capability gap / habit the edit targets.
    pub targets_mode: Option<String>,
    /// Task ids the edit predicts it will affect.
    pub predicted_affected: Vec<String>,
    /// Trigger condition — the exact checkable condition under which
    /// the mechanism activates. `"always"` is almost never right.
    pub trigger_condition: Option<String>,
    /// Three-part counterfactual: corrective (which cited failing
    /// tasks would have moved), preservative (which success habits
    /// this could disrupt and why it won't), transfer (why it
    /// generalizes).
    pub retroactive_check: Option<String>,
    /// What could break outside `predicted_affected`.
    pub regression_risk: Option<String>,
    /// Why a plain instruction edit would NOT fix this (or, for a
    /// prompt edit, why prose IS the right lever).
    pub why_not_lower_lever: Option<String>,
}

/// Hand-written, not `#[derive(Term)]`: `predicted_affected: Vec<String>` needs the prior
/// `#[serde(default)]` behavior (an LLM reply omitting the field decodes as empty, not a hard
/// parse error — `#[derive(Term)]`'s `Vec<_>` shape has no field-default support, same issue as
/// `git_history::ZoetropeSession::timeline`).
impl AsTerm for DeclaredEdit {
    fn to_term(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            ("id".to_string(), self.id.to_term()),
            ("component".to_string(), self.component.to_term()),
            ("hypothesis".to_string(), self.hypothesis.to_term()),
            ("targets_mode".to_string(), opt_to_term(&self.targets_mode)),
            (
                "predicted_affected".to_string(),
                SyntaxTerm::Fourth(
                    self.predicted_affected
                        .iter()
                        .map(AsTerm::to_term)
                        .collect(),
                ),
            ),
            (
                "trigger_condition".to_string(),
                opt_to_term(&self.trigger_condition),
            ),
            (
                "retroactive_check".to_string(),
                opt_to_term(&self.retroactive_check),
            ),
            (
                "regression_risk".to_string(),
                opt_to_term(&self.regression_risk),
            ),
            (
                "why_not_lower_lever".to_string(),
                opt_to_term(&self.why_not_lower_lever),
            ),
        ])
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, SyntaxError> {
        let SyntaxTerm::Bu(fields) = term else {
            return Err(SyntaxError::new("expected a B/U object"));
        };
        let get = |key: &str| {
            wirefold::codec::syntax::field(fields, key)
                .cloned()
                .unwrap_or(SyntaxTerm::Nb)
        };
        let predicted_affected = match wirefold::codec::syntax::field(fields, "predicted_affected")
        {
            Some(SyntaxTerm::Fourth(items)) => items
                .iter()
                .map(String::from_term)
                .collect::<Result<Vec<_>, _>>()?,
            Some(SyntaxTerm::Nb) | None => Vec::new(),
            Some(_) => return Err(SyntaxError::new("predicted_affected must be a list")),
        };
        Ok(DeclaredEdit {
            id: String::from_term(&get("id"))?,
            component: Component::from_term(&get("component"))?,
            hypothesis: String::from_term(&get("hypothesis"))?,
            targets_mode: opt_from_term(&get("targets_mode"))?,
            predicted_affected,
            trigger_condition: opt_from_term(&get("trigger_condition"))?,
            retroactive_check: opt_from_term(&get("retroactive_check"))?,
            regression_risk: opt_from_term(&get("regression_risk"))?,
            why_not_lower_lever: opt_from_term(&get("why_not_lower_lever"))?,
        })
    }
}

/// The proposer's `done()` reply — one candidate's edit list + summary.
#[derive(Debug, Clone, PartialEq, Term)]
pub struct DoneReply {
    pub summary: String,
    pub edits: Vec<DeclaredEdit>,
}

impl DoneReply {
    /// Parse a `done()` reply from the LLM's strict-JSON output.
    /// RRSI's protocol: the LLM's reply is exactly one JSON object
    /// `{"action": "done", "summary": "...", "edits": [...]}`; this
    /// function extracts the `summary` + `edits` and validates every
    /// edit's `component` tag.
    pub fn parse_llm_json(text: &str) -> Result<Self, ProposeError> {
        // The LLM is supposed to emit exactly one JSON object. We
        // tolerate leading / trailing whitespace and a single JSON
        // object extraction (RRSI's parser does the same — JSON is
        // sometimes wrapped in a fence by an upstream tool).
        let trimmed = text.trim();
        let value: Value = parse_json(trimmed).map_err(|e| ProposeError::BadJson {
            detail: format!("strict parse: {e}"),
        })?;
        if !value.is_object() {
            return Err(ProposeError::BadJson {
                detail: "done reply is not a JSON object".to_owned(),
            });
        }
        let obj = &value;
        if obj.get("action").and_then(Value::as_str) != Some("done") {
            return Err(ProposeError::NotDone);
        }
        let summary = obj
            .get("summary")
            .and_then(Value::as_str)
            .ok_or_else(|| ProposeError::MissingField {
                field: "summary".to_owned(),
            })?
            .to_owned();
        let edits_val = obj.get("edits").ok_or_else(|| ProposeError::MissingField {
            field: "edits".to_owned(),
        })?;
        let edits: Vec<DeclaredEdit> = <Vec<DeclaredEdit> as AsTerm>::from_term(edits_val)
            .map_err(|e| ProposeError::BadJson {
                detail: format!("edits parse: {}", e.msg),
            })?;
        // Per-edit validation: every declared edit must carry a
        // non-empty `id` and `hypothesis`; the `component` is
        // already validated by Component::from_term.
        for e in &edits {
            if e.id.is_empty() {
                return Err(ProposeError::EmptyField {
                    field: "id".to_owned(),
                });
            }
            if e.hypothesis.is_empty() {
                return Err(ProposeError::EmptyField {
                    field: format!("hypothesis (edit {})", e.id),
                });
            }
        }
        Ok(DoneReply { summary, edits })
    }
}

/// One candidate harness `H'` — the proposer's output, after the LLM
/// has emitted `done()` and the diff has been captured from git.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub variant: String,
    pub edits: Vec<EditTag>,
    /// The candidate's diff (captured from git after the proposer
    /// made its changes; the proposer never embeds the full diff in
    /// its JSON reply because the diff lives on disk at the
    /// worktree's level).
    pub diff: String,
    /// Optional git branch / commit the candidate was built on — the
    /// search loop's fast-forward reads these.
    pub branch: Option<String>,
    pub commit: Option<String>,
    /// The evaluation result for this candidate. `None` until the
    /// evaluator has run; the selection side refuses un-measured
    /// candidates.
    pub ev: Option<crate::memory::auto::rrsi::evaluate::EvalResult>,
    /// Gate-failure reason — `"critic_reject"` / `"smoke_fail"` /
    /// `"eval_invalid"` / etc. A candidate with a `gate_failure`
    /// does not enter the selection side; the history records it
    /// with `Outcome::NotEvaluated`.
    pub gate_failure: Option<String>,
    /// Free-form detail, surfaced in the history's `detail` field.
    pub detail: String,
}

impl Candidate {
    /// The distinct components touched by this candidate's edits —
    /// what the novelty term `nu_t` reads.
    #[must_use]
    pub fn components(&self) -> Vec<Component> {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for e in &self.edits {
            if seen.insert(e.component) {
                out.push(e.component);
            }
        }
        out
    }
}

/// The proposer's hand-off to the selection side. After the LLM
/// emits `done()`, the candidate is built, the diff is captured, and
/// the critic + evaluator run in sequence; the [`ProposeOutcome`]
/// carries the result through that pipeline.
#[allow(clippy::large_enum_variant)] // one outcome exists at a time, handed off once; boxing would churn every match site
#[derive(Debug, Clone, PartialEq)]
pub enum ProposeOutcome {
    /// A clean candidate — cleared the budget + critic gates; ready
    /// for the evaluator.
    Drafted(Candidate),
    /// The LLM produced a `done()` reply but its edit list violates
    /// the budget or tag rules; not advanced to evaluation.
    Refused { reason: String },
    /// The LLM produced no usable `done()` reply after the bounded
    /// repair attempts.
    Abandoned { reason: String },
}

impl ProposeOutcome {
    /// The candidate, if any. `None` for [`ProposeOutcome::Abandoned`].
    #[must_use]
    pub fn candidate(&self) -> Option<&Candidate> {
        match self {
            ProposeOutcome::Drafted(c) => Some(c),
            _ => None,
        }
    }
}

/// The validation pass on the LLM's `done()` reply against the
/// search loop's gates — `b_t` (annealed budget), tag validity
/// (every `component` ∈ [`K`]), and the reserved-slot rule (when
/// the stall flag fired, at least one edit must be on an untried
/// component).
pub struct EditBuilder<'a> {
    context: &'a ProposeContext,
}

impl<'a> EditBuilder<'a> {
    /// Build a builder for the given context.
    #[must_use]
    pub fn new(context: &'a ProposeContext) -> Self {
        Self { context }
    }

    /// Validate `reply` against the search loop's gates. Returns a
    /// [`ProposeOutcome::Drafted`] candidate on pass, a [`ProposeOutcome::Refused`]
    /// on a fixable failure (the caller can send it back to the LLM
    /// for a bounded repair loop), or a [`ProposeOutcome::Abandoned`]
    /// if the diff was empty (RRSI's protocol: a round that ships
    /// nothing tests nothing).
    pub fn validate(&self, reply: &DoneReply, diff: &str, variant: &str) -> ProposeOutcome {
        // 1. Empty diff is abandoned. RRSI: "you must ship a candidate;
        //    a round that ships nothing tests nothing."
        if diff.trim().is_empty() {
            return ProposeOutcome::Abandoned {
                reason: "empty diff: proposer shipped no changes".to_owned(),
            };
        }
        // 2. Edit budget: `||z_t||_0 <= b_t`. RRSI enforces this
        //    strictly — over-budget submissions are bounced back,
        //    never accepted.
        if reply.edits.len() > self.context.b_t {
            return ProposeOutcome::Refused {
                reason: format!(
                    "over budget: {} edits > b_t {}",
                    reply.edits.len(),
                    self.context.b_t
                ),
            };
        }
        // 3. Component tag validity — every declared `component` is
        //    already validated by Component::from_term against `K`,
        //    but we also assert uniqueness of ids (a duplicate id
        //    would silently merge two edits in the audit trail).
        let mut seen_ids = HashSet::new();
        for e in &reply.edits {
            if !seen_ids.insert(e.id.as_str()) {
                return ProposeOutcome::Refused {
                    reason: format!("duplicate edit id: {}", e.id),
                };
            }
        }
        // 4. Reserved-slot rule: when the stall flag fired AND
        //    there are untried components AND reserved_slots > 0,
        //    at least one edit must land on an untried component.
        //    RRSI enforces this so the search cannot "satisfy" an
        //    exploration slot by tagging a control-flow change as a
        //    fresh component (a relabeling that would silently widen
        //    `T_t` without touching machinery).
        if self.context.reserved_slots > 0 && !self.context.untried.is_empty() {
            let on_untried = reply
                .edits
                .iter()
                .any(|e| self.context.untried.contains(&e.component));
            if !on_untried {
                return ProposeOutcome::Refused {
                    reason: format!(
                        "reserved exploration slot: at least one edit must land on an \
                         untried component ({:?}); none did",
                        self.context
                            .untried
                            .iter()
                            .map(|c| c.as_str())
                            .collect::<Vec<_>>()
                    ),
                };
            }
        }
        // 5. Convert DeclaredEdit -> EditTag for the audit trail.
        let edits: Vec<EditTag> = reply
            .edits
            .iter()
            .map(|e| EditTag {
                id: e.id.clone(),
                component: e.component,
                hypothesis: Some(e.hypothesis.clone()),
            })
            .collect();
        ProposeOutcome::Drafted(Candidate {
            variant: variant.to_owned(),
            edits,
            diff: diff.to_owned(),
            branch: None,
            commit: None,
            ev: None,
            gate_failure: None,
            detail: String::new(),
        })
    }
}

/// Every honest way the proposer can fail — the gates that bounce a
/// `done()` reply back to the LLM, or the parse errors that
/// permanently abandon a candidate.
#[derive(Debug, thiserror::Error)]
pub enum ProposeError {
    #[error("proposer json: {detail}")]
    BadJson { detail: String },
    #[error("proposer: not a done() reply")]
    NotDone,
    #[error("proposer: missing field `{field}`")]
    MissingField { field: String },
    #[error("proposer: empty field `{field}`")]
    EmptyField { field: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(b_t: usize) -> ProposeContext {
        ProposeContext {
            t: 0,
            b_t,
            reserved_slots: 0,
            untried: vec![],
            analyst_summary: String::new(),
            history: vec![],
            prune_set: vec![],
            delta: 0.005,
            S_star: 0.95,
        }
    }

    fn edit(id: &str, c: Component) -> DeclaredEdit {
        DeclaredEdit {
            id: id.to_owned(),
            component: c,
            hypothesis: format!("h_{id}"),
            targets_mode: None,
            predicted_affected: vec![],
            trigger_condition: None,
            retroactive_check: None,
            regression_risk: None,
            why_not_lower_lever: None,
        }
    }

    fn reply(edits: Vec<DeclaredEdit>) -> DoneReply {
        DoneReply {
            summary: "ok".to_owned(),
            edits,
        }
    }

    #[test]
    fn empty_diff_is_abandoned_not_refused() {
        let c = ctx(4);
        let b = EditBuilder::new(&c);
        let out = b.validate(&reply(vec![edit("C1", Component::Prompt)]), "", "A");
        assert!(matches!(out, ProposeOutcome::Abandoned { .. }));
    }

    #[test]
    fn over_budget_is_refused() {
        // b_t = 2 but proposer shipped 3 edits.
        let c = ctx(2);
        let b = EditBuilder::new(&c);
        let out = b.validate(
            &reply(vec![
                edit("C1", Component::Prompt),
                edit("C2", Component::ControlFlow),
                edit("C3", Component::Config),
            ]),
            "+# change\n",
            "A",
        );
        match out {
            ProposeOutcome::Refused { reason } => assert!(reason.contains("over budget")),
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn at_budget_is_accepted() {
        // b_t = 2, 2 edits → pass.
        let c = ctx(2);
        let b = EditBuilder::new(&c);
        let out = b.validate(
            &reply(vec![
                edit("C1", Component::Prompt),
                edit("C2", Component::ControlFlow),
            ]),
            "+# change\n",
            "A",
        );
        assert!(matches!(out, ProposeOutcome::Drafted(_)));
    }

    #[test]
    fn duplicate_edit_ids_are_refused() {
        let c = ctx(4);
        let b = EditBuilder::new(&c);
        let out = b.validate(
            &reply(vec![
                edit("C1", Component::Prompt),
                edit("C1", Component::ControlFlow),
            ]),
            "+# change\n",
            "A",
        );
        match out {
            ProposeOutcome::Refused { reason } => assert!(reason.contains("duplicate edit id")),
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn reserved_slot_requires_untried_component() {
        // reserved_slots = 1, untried = [Skill]; candidate has no edit on Skill.
        let mut c = ctx(4);
        c.reserved_slots = 1;
        c.untried = vec![Component::Skill];
        let b = EditBuilder::new(&c);
        let out = b.validate(
            &reply(vec![edit("C1", Component::Prompt)]),
            "+# change\n",
            "A",
        );
        match out {
            ProposeOutcome::Refused { reason } => {
                assert!(reason.contains("reserved exploration slot"))
            }
            other => panic!("expected Refused, got {other:?}"),
        }
    }

    #[test]
    fn reserved_slot_satisfied_passes() {
        let mut c = ctx(4);
        c.reserved_slots = 1;
        c.untried = vec![Component::Skill];
        let b = EditBuilder::new(&c);
        let out = b.validate(
            &reply(vec![edit("C1", Component::Skill)]),
            "+# change\n",
            "A",
        );
        assert!(matches!(out, ProposeOutcome::Drafted(_)));
    }

    #[test]
    fn reserved_slot_skipped_when_no_untried_components() {
        // reserved_slots = 1 but untried = [] → rule is a no-op.
        let mut c = ctx(4);
        c.reserved_slots = 1;
        c.untried = vec![];
        let b = EditBuilder::new(&c);
        let out = b.validate(
            &reply(vec![edit("C1", Component::Prompt)]),
            "+# change\n",
            "A",
        );
        assert!(matches!(out, ProposeOutcome::Drafted(_)));
    }

    #[test]
    fn parse_done_reply_valid_json() {
        let text = r#"{"action": "done", "summary": "ok", "edits": [
            {"id": "C1", "component": "prompt", "hypothesis": "tighten prose"}
        ]}"#;
        let r = DoneReply::parse_llm_json(text).unwrap();
        assert_eq!(r.summary, "ok");
        assert_eq!(r.edits.len(), 1);
        assert_eq!(r.edits[0].component, Component::Prompt);
    }

    #[test]
    fn parse_done_reply_rejects_non_done_action() {
        let text = r#"{"action": "list_files"}"#;
        assert!(matches!(
            DoneReply::parse_llm_json(text),
            Err(ProposeError::NotDone)
        ));
    }

    #[test]
    fn parse_done_reply_rejects_missing_summary() {
        let text = r#"{"action": "done", "edits": []}"#;
        match DoneReply::parse_llm_json(text) {
            Err(ProposeError::MissingField { field }) => assert_eq!(field, "summary"),
            other => panic!("expected MissingField, got {other:?}"),
        }
    }

    #[test]
    fn parse_done_reply_rejects_empty_id() {
        let text = r#"{"action": "done", "summary": "ok", "edits": [
            {"id": "", "component": "prompt", "hypothesis": "h"}
        ]}"#;
        assert!(matches!(
            DoneReply::parse_llm_json(text),
            Err(ProposeError::EmptyField { .. })
        ));
    }

    #[test]
    fn parse_done_reply_rejects_unknown_component() {
        // Component::from_term refuses a non-K string with a parse error.
        let text = r#"{"action": "done", "summary": "ok", "edits": [
            {"id": "C1", "component": "totally_not_a_component", "hypothesis": "h"}
        ]}"#;
        assert!(matches!(
            DoneReply::parse_llm_json(text),
            Err(ProposeError::BadJson { .. })
        ));
    }

    #[test]
    fn candidate_components_dedup() {
        // Two skill edits + one memory edit → 2 distinct components.
        let c = Candidate {
            variant: "A".to_owned(),
            edits: vec![
                EditTag {
                    id: "C1".to_owned(),
                    component: Component::Skill,
                    hypothesis: None,
                },
                EditTag {
                    id: "C2".to_owned(),
                    component: Component::Skill,
                    hypothesis: None,
                },
                EditTag {
                    id: "C3".to_owned(),
                    component: Component::Memory,
                    hypothesis: None,
                },
            ],
            diff: "+".to_owned(),
            branch: None,
            commit: None,
            ev: None,
            gate_failure: None,
            detail: String::new(),
        };
        let comps = c.components();
        assert_eq!(comps.len(), 2);
        assert!(comps.contains(&Component::Skill));
        assert!(comps.contains(&Component::Memory));
    }

    #[test]
    fn prompt_payload_is_deterministic() {
        // Same context, same bytes — auditable.
        let mut c = ctx(4);
        c.reserved_slots = 1;
        c.untried = vec![Component::Skill];
        c.analyst_summary = "trace-X failed at step 12".to_owned();
        c.S_star = 0.92;
        let p1 = c.to_prompt_payload();
        let p2 = c.to_prompt_payload();
        assert_eq!(p1, p2);
        // Sanity: the payload names the components vocabulary.
        assert!(p1.contains("\"components\""));
        assert!(p1.contains("\"prompt\""));
        assert!(p1.contains("\"skill\""));
    }
}

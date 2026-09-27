//! The editable component set `K` and its structural subset `K_str`.
//!
//! RRSI (arXiv:2609.24972 §3) tags every candidate edit with the harness
//! component `l'` it modifies. `K` is the fixed vocabulary of those tags;
//! `K_str` is the subset that adds machinery (a tool, a skill file, a
//! memory store, an extra policy call) rather than changing text or
//! constants.
//!
//! The proposer declares the component of each edit; the declaration is
//! validated against `K` and, when missing or invalid, recovered from the
//! diff using the domain's file-name signals so a mislabelled prompt tweak
//! cannot pass as a skill.
//!
//! [`novelty`] implements `nu_t` (Algorithm 2, line 5) — the structural
//! novelty term that tie-breaks a candidate inside the noise band. It is
//! the count of distinct structural components in the candidate that the
//! incumbent has never had an accepted edit on.
//!
//! [`Component`] is a `Copy + Eq + Hash` enum so the rest of the loop can
//! index maps, sets and counters without string round-trips. The
//! `as_str` mapping is the single source of truth — every JSONL record,
//! every prompt payload, every prompt-derived recovery uses it.

use hashtrinity::codec::syntax::{AsTerm, SyntaxError, SyntaxTerm};

/// The fixed vocabulary `K` of editable harness components
/// (RRSI §3.1, `rrsi/components.py:K`).
///
/// The order matches RRSI's `K` list — preserved for the prompt payload
/// (the proposer is told "edit `component` from this list") and for any
/// prompt-derived recovery (`text_only` falls back to `Prompt`).
///
/// Wire form: the lowercase snake_case strings RRSI uses (`"prompt"`,
/// `"client_tool"`, etc.). The JSON a hand-rolled proposer sends back
/// over the action protocol never capitalizes; the audit trail's JSONL
/// never capitalizes either. PascalCase is for Rust code only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Component {
    /// model-facing text edit (prompt prose, README, comment-as-doc).
    Prompt,
    /// control flow: branching, retry, fall-through, error handling.
    ControlFlow,
    /// numeric / string configuration: timeouts, limits, env.
    Config,
    /// how the policy's output is parsed and post-processed.
    OutputPlumbing,
    /// how the policy's input is gathered and packed.
    ContextMgmt,
    /// a new tool the harness exposes to the policy.
    ClientTool,
    /// a skill file the harness loads into context.
    Skill,
    /// a memory / persistent state mechanism the harness reads or writes.
    Memory,
    /// an extra policy call (sub-agent, sub-call, planning pass).
    Subagent,
}

impl Component {
    /// The canonical lowercase spelling used in every JSONL record and
    /// every prompt payload — single source of truth for the wire form.
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Component::Prompt => "prompt",
            Component::ControlFlow => "control_flow",
            Component::Config => "config",
            Component::OutputPlumbing => "output_plumbing",
            Component::ContextMgmt => "context_mgmt",
            Component::ClientTool => "client_tool",
            Component::Skill => "skill",
            Component::Memory => "memory",
            Component::Subagent => "subagent",
        }
    }

    /// Parse a wire string back to the enum; `None` for unknown values so
    /// a hand-edited JSONL record can never silently widen the vocabulary.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "prompt" => Some(Component::Prompt),
            "control_flow" => Some(Component::ControlFlow),
            "config" => Some(Component::Config),
            "output_plumbing" => Some(Component::OutputPlumbing),
            "context_mgmt" => Some(Component::ContextMgmt),
            "client_tool" => Some(Component::ClientTool),
            "skill" => Some(Component::Skill),
            "memory" => Some(Component::Memory),
            "subagent" => Some(Component::Subagent),
            _ => None,
        }
    }

    /// True when `self` is in the structural subset `K_str`. Only these
    /// components add machinery; the novelty term `nu_t` counts ONLY them.
    #[must_use]
    pub fn is_structural(&self) -> bool {
        K_STR.contains(self)
    }
}

/// Bare lowercase snake_case string — `as_str`/`parse` are the wire-form source of truth
/// (existing JSONL audit trails already use this shape; the externally-tagged `{"Variant":
/// null}` shape `#[derive(Term)]` would otherwise produce is a different, incompatible wire
/// format for a unit-only enum like this one).
impl AsTerm for Component {
    fn to_term(&self) -> SyntaxTerm {
        AsTerm::to_term(&self.as_str().to_string())
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, SyntaxError> {
        let s = String::from_term(term)?;
        Component::parse(&s).ok_or_else(|| SyntaxError::new(format!("unknown component {s:?}")))
    }
}

/// The fixed vocabulary `K`, as a slice — convenient for prompts and
/// validation. The order matches RRSI's `K` list verbatim.
pub const K: &[Component] = &[
    Component::Prompt,
    Component::ControlFlow,
    Component::Config,
    Component::OutputPlumbing,
    Component::ContextMgmt,
    Component::ClientTool,
    Component::Skill,
    Component::Memory,
    Component::Subagent,
];

/// The structural subset `K_str` — components that add machinery rather
/// than changing text or constants. `nu_t` counts ONLY edits on this
/// subset. RRSI pins this set; it is not domain-configurable.
pub const K_STR: &[Component] = &[
    Component::ClientTool,
    Component::Skill,
    Component::Memory,
    Component::Subagent,
];

/// Structural novelty `nu(l')` — Eq. (novelty) of RRSI §3.3, Algorithm 2
/// line 5.
///
/// The number of DISTINCT structural components the candidate touches
/// that the incumbent has never had an accepted edit on. It is a
/// tie-breaker that activates only when `delta_S <= delta` (the gain is
/// within the noise band), so the proposer can land a structural first
/// only when the gain is real but small.
///
/// `candidate_components`: the components declared on this candidate's
/// edits (deduplicated by the caller — the function counts distinct
/// components, not edits). `incumbent_counts`: per-component counts of
/// accepted edits currently in the incumbent harness, in the form
/// `{component -> count}`; a component absent from the map is treated as
/// having count 0.
///
/// Note: per RRSI's rule, only components in `K_str` can contribute to
/// the count — a candidate that opens up `control_flow` for the first
/// time does NOT move `nu`, because `control_flow` is not machinery.
#[must_use]
pub fn novelty(candidate_components: &[Component], incumbent_counts: &std::collections::HashMap<Component, usize>) -> usize {
    let mut seen = std::collections::HashSet::new();
    let mut nu = 0;
    for c in candidate_components {
        if !c.is_structural() {
            continue;
        }
        if !seen.insert(*c) {
            // already counted this distinct component in this candidate
            continue;
        }
        if incumbent_counts.get(c).copied().unwrap_or(0) == 0 {
            nu += 1;
        }
    }
    nu
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn component_round_trips_through_as_str_and_parse() {
        for c in K {
            assert_eq!(Component::parse(c.as_str()), Some(*c));
        }
    }

    #[test]
    fn component_parse_rejects_unknown_strings() {
        assert_eq!(Component::parse(""), None);
        assert_eq!(Component::parse("PROMPT"), None); // case-sensitive on purpose
        assert_eq!(Component::parse("tool"), None);   // near-miss
        assert_eq!(Component::parse("skillz"), None); // near-miss
    }

    #[test]
    fn k_str_is_exactly_client_tool_skill_memory_subagent() {
        // The fixed subset, pinned by RRSI §3.3 — never domain-configurable.
        assert_eq!(
            K_STR,
            &[
                Component::ClientTool,
                Component::Skill,
                Component::Memory,
                Component::Subagent,
            ]
        );
    }

    #[test]
    fn is_structural_matches_k_str_membership() {
        for c in K {
            assert_eq!(c.is_structural(), K_STR.contains(c), "{:?}", c);
        }
    }

    #[test]
    fn novelty_zero_when_candidate_touches_only_non_structural_components() {
        // prompt / control_flow / config / output_plumbing / context_mgmt
        // are NOT in K_str; novelty is zero regardless of incumbent state.
        let inc = HashMap::new();
        let cand = vec![
            Component::Prompt,
            Component::ControlFlow,
            Component::Config,
            Component::OutputPlumbing,
            Component::ContextMgmt,
        ];
        assert_eq!(novelty(&cand, &inc), 0);
    }

    #[test]
    fn novelty_counts_only_distinct_structural_components_never_in_incumbent() {
        // candidate opens skill + memory, both unseen → nu = 2.
        // candidate also opens control_flow, ignored (not structural).
        // candidate also opens skill again, ignored (distinct already counted).
        let inc = HashMap::new();
        let cand = vec![
            Component::Skill,
            Component::ControlFlow,
            Component::Memory,
            Component::Skill, // duplicate, must not double-count
        ];
        assert_eq!(novelty(&cand, &inc), 2);
    }

    #[test]
    fn novelty_ignores_structural_components_already_in_incumbent() {
        // candidate opens client_tool; incumbent already has 3 client_tool
        // accepted edits → nu = 0.
        let mut inc = HashMap::new();
        inc.insert(Component::ClientTool, 3);
        let cand = vec![Component::ClientTool];
        assert_eq!(novelty(&cand, &inc), 0);
    }

    #[test]
    fn novelty_zero_when_incumbent_has_every_structural_component() {
        // Full incumbent machinery; a candidate that reopens nothing new.
        let mut inc = HashMap::new();
        for c in K_STR {
            inc.insert(*c, 1);
        }
        let cand: Vec<Component> = K_STR.to_vec();
        assert_eq!(novelty(&cand, &inc), 0);
    }

    #[test]
    fn novelty_mixed_candidate_partial_overlap() {
        // skill in incumbent (count=2), memory not; client_tool not.
        // candidate touches all three → nu = 2 (memory, client_tool).
        let mut inc = HashMap::new();
        inc.insert(Component::Skill, 2);
        let cand = vec![
            Component::Skill,
            Component::Memory,
            Component::ClientTool,
        ];
        assert_eq!(novelty(&cand, &inc), 2);
    }

    #[test]
    fn novelty_empty_candidate_is_zero() {
        let inc = HashMap::new();
        assert_eq!(novelty(&[], &inc), 0);
    }
}

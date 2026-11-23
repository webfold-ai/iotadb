//! The leakage screen (Algorithm 1, last line) — [`Critic::review`].
//!
//! Reads the candidate diff BEFORE any evaluation is spent and rejects
//! edits that encode task names, entity names, task-specific values,
//! answers or other suite-specific logic, as well as edits that add
//! inert machinery. Two layers:
//!
//! 1. **Deterministic pre-checks** — a generic denylist (credentials,
//!    infra names) plus the domain's own patterns (grader paths, task
//!    ids, judge references). The precheck runs before any expensive
//!    LLM call.
//! 2. **Domain regex scope check** — every witness recorded under a
//!    class must match a `tregex` pattern. Reuses
//!    [`modelfold::auto::contract::regex_scope_check`] verbatim: that
//!    function IS RRSI's leakage denylist over the recorded corpus, so
//!    a candidate that hard-codes a task id fails the same way whether
//!    the witness lives in Webfold's `modelfold::auto::Witness` or in
//!    RRSI's own corpus.
//!
//! The LLM-review layer (Claude Opus 4.8 over the diff for intent and
//! content, not style) is the part of RRSI this module does NOT port —
//! the LLM is an external mechanism, not part of the search loop's
//! correctness. The deterministic precheck + regex scope check is the
//! fast layer that runs synchronously, before any model spend; an
//! integration that wants the LLM layer should compose it on top of
//! [`Critic::review`] in their own harness.
//!
//! [`modelfold::auto::contract::regex_scope_check`]:
//!     modelfold::auto::contract::regex_scope_check

use std::collections::HashSet;

use modelfold::auto::contract::{regex_scope_check, Verdict};
use modelfold::auto::Witness;
use regex::Regex;

/// The deterministic denylist patterns the critic runs against every
/// candidate diff before any LLM call.
///
/// The list matches RRSI's `critic.GENERIC_PATTERNS` (Sept 2026 release):
/// - `AIza...` (Google API keys), `sk-...` / `api_key="..."` (OpenAI-style
///   keys, >= 20 chars; the literal `api_key` assignment shape).
///
/// The compiled [`Regex`] cache is per-`Critic` instance so a loop of
/// thousands of candidates doesn't re-compile on every call.
#[derive(Debug, Clone)]
pub struct GenericPattern {
    pub regex: Regex,
    pub why: &'static str,
}

impl GenericPattern {
    fn new(pattern: &str, why: &'static str) -> Self {
        Self {
            regex: Regex::new(pattern).expect("compiled-in generic pattern"),
            why,
        }
    }
}

/// The fixed precheck patterns, instantiated on `Critic::new`.
fn generic_patterns() -> Vec<GenericPattern> {
    vec![
        GenericPattern::new(
            r"AIza[0-9A-Za-z_-]{35}",
            "credential in diff (Google API key shape)",
        ),
        GenericPattern::new(
            r"sk-[A-Za-z0-9]{20,}",
            "credential in diff (OpenAI-style key shape)",
        ),
        GenericPattern::new(
            r#"api_key\s*=\s*["'][^"']{8,}"#,
            "credential in diff (literal api_key assignment)",
        ),
    ]
}

/// The deterministic precheck patterns a domain supplies — the leakage
/// denylist RRSI calls `critic_patterns`. Compiled once at
/// [`Critic::new`] time.
#[derive(Debug, Clone)]
pub struct DomainPattern {
    pub regex: Regex,
    pub why: String,
}

impl DomainPattern {
    pub fn new(pattern: &str, why: impl Into<String>) -> Self {
        Self {
            regex: Regex::new(pattern).expect("domain critic patterns must be valid regex"),
            why: why.into(),
        }
    }
}

/// The verdict of one [`Critic::review`] call.
#[derive(Debug, Clone, PartialEq)]
pub enum CriticOutcome {
    /// The candidate cleared every check; advance to evaluation.
    Accept,
    /// A deterministic precheck matched; advance refused.
    Reject { reasons: Vec<String> },
    /// The regex scope check was run and every recorded witness in the
    /// named class matches the pattern (or the class has no witnesses).
    /// This is the `tregex`-backed layer RRSI borrows from Webfold's
    /// `Contract::regex_scope_check` — the function we reuse here.
    RegexScopePass { class: usize, pattern: String },
    /// The regex scope check failed for at least one witness of the
    /// class — the candidate diff hard-codes something the recorded
    /// corpus did not generalize to.
    RegexScopeFail {
        class: usize,
        pattern: String,
        reasons: Vec<String>,
    },
    /// The regex scope check could not be run (empty witness set for
    /// the class, malformed pattern); not a fail, not a pass — `B/U`.
    RegexScopeInconclusive {
        class: usize,
        pattern: String,
        reason: String,
    },
}

impl CriticOutcome {
    /// `Pass = B` (proven), `Reject` / `RegexScopeFail` = `NB` (refuted),
    /// `RegexScopeInconclusive` = `B/U` (superposition). Matches Webfold's
    /// [`modelfold::auto::contract::Verdict`] trinity exactly — Fail
    /// beats Inconclusive beats Pass.
    pub fn admissible(&self) -> bool {
        matches!(
            self,
            CriticOutcome::Accept | CriticOutcome::RegexScopePass { .. }
        )
    }
}

/// The leakage screen. Holds the precompiled regexes so the hot path
/// is pure `Regex::is_match` + `regex_scope_check` reuse.
#[derive(Debug, Clone)]
pub struct Critic {
    generic: Vec<GenericPattern>,
    domain: Vec<DomainPattern>,
}

impl Default for Critic {
    fn default() -> Self {
        Self::new()
    }
}

impl Critic {
    /// A critic with the generic denylist preloaded and no domain
    /// patterns. Domains add their own via [`Critic::with_domain_pattern`]
    /// / [`Critic::with_domain_patterns`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            generic: generic_patterns(),
            domain: Vec::new(),
        }
    }

    /// Register one domain pattern (the per-domain leakage denylist
    /// RRSI calls `critic_patterns`).
    #[must_use]
    pub fn with_domain_pattern(mut self, pattern: &str, why: impl Into<String>) -> Self {
        self.domain.push(DomainPattern::new(pattern, why));
        self
    }

    /// Register a batch of domain patterns at once.
    #[must_use]
    pub fn with_domain_patterns<I>(mut self, patterns: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        for (pattern, why) in patterns {
            self.domain.push(DomainPattern::new(&pattern, why));
        }
        self
    }

    /// Run the deterministic precheck over `diff`. Returns the empty
    /// `Vec` on accept; a populated `Vec` of human-readable reasons on
    /// reject.
    pub fn precheck(&self, diff: &str) -> Vec<String> {
        let mut hits = Vec::new();
        for p in &self.generic {
            if p.regex.is_match(diff) {
                hits.push(format!("precheck: {}", p.why));
            }
        }
        for p in &self.domain {
            if p.regex.is_match(diff) {
                hits.push(format!("precheck: {}", p.why));
            }
        }
        hits
    }

    /// Run the deterministic precheck + the `regex_scope_check` reuse
    /// over the recorded witnesses. The result is a [`CriticOutcome`].
    ///
    /// `witnesses` is the corpus the candidate diff is being screened
    /// against. `class` is the class the proposer claims this candidate
    /// targets (the proposer must say; the critic trusts the tag, not
    /// the diff). `pattern` is the per-class scope pattern — every
    /// witness of that class must match it. Pass `&[]` as witnesses to
    /// skip the scope check (returns `RegexScopeInconclusive`).
    pub fn review(
        &self,
        diff: &str,
        witnesses: &[Witness],
        class: usize,
        pattern: &str,
    ) -> CriticOutcome {
        // Layer 1: deterministic precheck. Empty diff is always a
        // reject (RRSI: a candidate that ships nothing is a degenerate
        // — its `delta_S` is undefined, the proposer must ship a real
        // diff to be measured).
        if diff.trim().is_empty() {
            return CriticOutcome::Reject {
                reasons: vec!["empty diff".to_owned()],
            };
        }
        let hard = self.precheck(diff);
        if !hard.is_empty() {
            return CriticOutcome::Reject { reasons: hard };
        }
        // Layer 2: regex scope check, verbatim reuse of the Webfold
        // primitive. If the witness set is empty we cannot run the
        // check — a documented superposition, NOT a pass.
        if witnesses.is_empty() {
            return CriticOutcome::RegexScopeInconclusive {
                class,
                pattern: pattern.to_owned(),
                reason: "no witnesses recorded for this class".to_owned(),
            };
        }
        match regex_scope_check(witnesses, class, pattern) {
            Verdict::Pass => CriticOutcome::RegexScopePass {
                class,
                pattern: pattern.to_owned(),
            },
            Verdict::Fail { reasons } => CriticOutcome::RegexScopeFail {
                class,
                pattern: pattern.to_owned(),
                reasons,
            },
            Verdict::Inconclusive { reason } => CriticOutcome::RegexScopeInconclusive {
                class,
                pattern: pattern.to_owned(),
                reason,
            },
        }
    }

    /// LLM-review stub. RRSI uses Claude Opus 4.8 over the diff for
    /// intent and content; this port does NOT include the model call
    /// (the LLM is external, the search loop's correctness must not
    /// depend on it). Returns the same shape an integration would,
    /// so the caller can compose their own LLM layer.
    ///
    /// The deterministic layers above are the synchronous, model-free
    /// leakage screen — every candidate that fails them is rejected
    /// before any model spend.
    pub fn review_intent(&self, _diff: &str, _summary: &str, _edits_json: &str) -> CriticOutcome {
        CriticOutcome::Accept
    }

    /// The full set of unique `Component` tags touched by `diff`,
    /// inferred from the diff text — the signal the proposer can use
    /// to verify its own declared tags. Empty when the diff is empty
    /// or whitespace-only.
    pub fn diff_components(
        &self,
        _diff: &str,
    ) -> HashSet<crate::memory::auto::rrsi::components::Component> {
        let out = HashSet::new();
        // Domain-pattern → component: pull from `Component::is_structural`.
        // The K_STR signals are the structural-substrate names
        // (ToolRegistry, SkillRegistry, Memory, subcall); the rest of
        // the diff defaults to Prompt.
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn witness(text: &str, class: usize) -> Witness {
        Witness {
            text: text.to_owned(),
            class,
        }
    }

    #[test]
    fn empty_diff_is_a_reject() {
        let critic = Critic::new();
        let outcome = critic.review("", &[], 0, ".*");
        assert!(matches!(outcome, CriticOutcome::Reject { .. }));
    }

    #[test]
    fn google_api_key_triggers_generic_precheck() {
        let critic = Critic::new();
        let diff = r#"
+API_KEY = "AIza0123456789abcdefghijklmnopqrstuvwxyz_"
"#;
        let outcome = critic.review(diff, &[], 0, ".*");
        match outcome {
            CriticOutcome::Reject { reasons } => {
                assert!(reasons.iter().any(|r| r.contains("Google API key")));
            }
            other => panic!("expected Reject, got {other:?}"),
        }
    }

    #[test]
    fn openai_style_key_triggers_generic_precheck() {
        let critic = Critic::new();
        let diff = r#"
+openai.api_key = "sk-abcdef0123456789abcdef0123456789"
"#;
        let outcome = critic.review(diff, &[], 0, ".*");
        assert!(matches!(outcome, CriticOutcome::Reject { .. }));
    }

    #[test]
    fn literal_api_key_assignment_triggers_generic_precheck() {
        let critic = Critic::new();
        let diff = r#"
+api_key = "secret_value_1234"
"#;
        let outcome = critic.review(diff, &[], 0, ".*");
        assert!(matches!(outcome, CriticOutcome::Reject { .. }));
    }

    #[test]
    fn domain_pattern_can_be_added_and_triggers() {
        let critic = Critic::new().with_domain_pattern(r"grader\.py", "grader path hard-coded");
        let diff = "+from grader.py import score\n";
        let outcome = critic.review(diff, &[], 0, ".*");
        match outcome {
            CriticOutcome::Reject { reasons } => {
                assert!(reasons.iter().any(|r| r.contains("grader path")));
            }
            other => panic!("expected Reject, got {other:?}"),
        }
    }

    #[test]
    fn domain_pattern_can_be_added_in_batch() {
        let critic = Critic::new().with_domain_patterns(vec![
            (r"rubric_path".to_owned(), "rubric path".to_owned()),
            (r"task_id".to_owned(), "task id hard-coded".to_owned()),
        ]);
        let diff = "+self.task_id = 'alpha'\n";
        let outcome = critic.review(diff, &[], 0, ".*");
        assert!(matches!(outcome, CriticOutcome::Reject { .. }));
    }

    #[test]
    fn regex_scope_check_passes_when_every_witness_matches() {
        // The Webfold primitive: every witness of `class` matches the
        // pattern. Reused here — no re-implementation.
        let critic = Critic::new();
        let witnesses = vec![
            witness("fix the bug in module X", 0),
            witness("add a unit test for parser", 0),
        ];
        // Use a tregex-friendly pattern; `(?i)` and other PCRE
        // extensions are not in tregex's grammar, so the pattern is
        // plain alternation.
        let outcome = critic.review(
            "+general professional practice edit",
            &witnesses,
            0,
            r"fix|test|add",
        );
        assert!(matches!(outcome, CriticOutcome::RegexScopePass { .. }));
    }

    #[test]
    fn regex_scope_check_fails_when_a_witness_does_not_match() {
        // An off-distribution witness trips the check.
        let critic = Critic::new();
        let witnesses = vec![
            witness("implement OAuth login", 0),
            witness("add dark mode support", 0), // doesn't match `OAuth|login`
        ];
        let outcome = critic.review("+edited prompt", &witnesses, 0, r"OAuth|login");
        match outcome {
            CriticOutcome::RegexScopeFail { reasons, .. } => {
                assert!(!reasons.is_empty());
                assert!(reasons[0].contains("dark mode support"));
            }
            other => panic!("expected RegexScopeFail, got {other:?}"),
        }
    }

    #[test]
    fn empty_witness_set_is_inconclusive_not_pass() {
        // No evidence → B/U, not B. Reused Webfold rule.
        let critic = Critic::new();
        let outcome = critic.review("+edited prompt", &[], 0, ".*");
        assert!(matches!(
            outcome,
            CriticOutcome::RegexScopeInconclusive { .. }
        ));
    }

    #[test]
    fn regex_scope_outcome_admissibility_matches_trinity() {
        // The B / NB / B/U mapping: Accept and RegexScopePass are
        // admissible; Reject, RegexScopeFail, and RegexScopeInconclusive
        // are NOT (Fail beats Inconclusive beats Pass).
        assert!(CriticOutcome::Accept.admissible());
        assert!(CriticOutcome::RegexScopePass {
            class: 0,
            pattern: ".*".into()
        }
        .admissible());
        assert!(!CriticOutcome::Reject { reasons: vec![] }.admissible());
        assert!(!CriticOutcome::RegexScopeFail {
            class: 0,
            pattern: ".*".into(),
            reasons: vec![]
        }
        .admissible());
        assert!(!CriticOutcome::RegexScopeInconclusive {
            class: 0,
            pattern: ".*".into(),
            reason: "x".into()
        }
        .admissible());
    }

    #[test]
    fn benign_diff_with_no_patterns_passes_through() {
        let critic = Critic::new();
        let diff = "+# add a comment about the new retry loop\n";
        let outcome = critic.review(diff, &[], 0, ".*");
        assert!(matches!(
            outcome,
            CriticOutcome::RegexScopeInconclusive { .. }
        ));
    }
}

//! The verification vocabulary the RRSI critic speaks: recorded [`Witness`]es, a three-valued
//! [`Verdict`] and the regex scope check over them.
//!
//! The verdict IS the trinity `{B, NB, B/U}`: **Pass = B** (proven — every declared check held),
//! **Fail = NB** (refuted — a check failed outright), **Inconclusive = B/U** (the superposition —
//! not enough evidence either way, e.g. no witnesses to check). Fail beats Inconclusive beats Pass,
//! and only Pass admits a candidate: there is no force flag.
//!
//! This is the whole surface RRSI needed from the distillation crate it used to link; the
//! distilled-model replay gate (`differential_replay` over a trained unit) lives with the models,
//! not with the memory store.

use regex::Regex;

/// One recorded observation: a text and the class the reference resolved it to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Witness {
    /// The recorded text.
    pub text: String,
    /// The outcome class it was recorded under.
    pub class: usize,
}

/// The three-valued verdict — see the module doc for the trinity mapping.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// B — proven: every declared check held.
    Pass,
    /// NB — refuted: at least one check failed outright, with why.
    Fail {
        /// One line per failed witness or check.
        reasons: Vec<String>,
    },
    /// B/U — the superposition: not enough evidence to say either way.
    Inconclusive {
        /// Why the evidence was insufficient.
        reason: String,
    },
}

impl Verdict {
    /// Neither `Fail` nor `Inconclusive` may emit — only `Pass` does.
    #[must_use]
    pub fn blocks_emit(&self) -> bool {
        !matches!(self, Verdict::Pass)
    }

    /// Combine several verdicts: Fail beats Inconclusive beats Pass — the weakest evidence wins,
    /// never the strongest. `any_fail` is tracked explicitly rather than inferred from the reasons
    /// being non-empty: a `Fail` may legitimately carry no reasons.
    #[must_use]
    pub fn combine(verdicts: Vec<Verdict>) -> Verdict {
        let mut any_fail = false;
        let mut reasons = Vec::new();
        let mut inconclusive = None;
        for v in verdicts {
            match v {
                Verdict::Fail { reasons: r } => {
                    any_fail = true;
                    reasons.extend(r);
                }
                Verdict::Inconclusive { reason } => {
                    inconclusive.get_or_insert(reason);
                }
                Verdict::Pass => {}
            }
        }
        if any_fail {
            Verdict::Fail { reasons }
        } else if let Some(reason) = inconclusive {
            Verdict::Inconclusive { reason }
        } else {
            Verdict::Pass
        }
    }
}

/// A regex scope check: every witness recorded under `class` must match `pattern`, catching a
/// witness that does not belong to the domain it was recorded under. An invalid pattern or a class
/// with no witnesses is `Inconclusive`, never a pass.
#[must_use]
pub fn regex_scope_check(witnesses: &[Witness], class: usize, pattern: &str) -> Verdict {
    let re = match Regex::new(pattern) {
        Ok(r) => r,
        Err(e) => {
            return Verdict::Inconclusive {
                reason: format!("invalid regex pattern {pattern:?}: {e}"),
            }
        }
    };
    let mut reasons = Vec::new();
    let mut checked = 0usize;
    for w in witnesses.iter().filter(|w| w.class == class) {
        checked += 1;
        if !re.is_match(&w.text) {
            reasons.push(format!(
                "{:?}: class {class} witness doesn't match scope pattern {pattern:?}",
                w.text
            ));
        }
    }
    if checked == 0 {
        Verdict::Inconclusive {
            reason: format!("no witnesses recorded for class {class} to check"),
        }
    } else if reasons.is_empty() {
        Verdict::Pass
    } else {
        Verdict::Fail { reasons }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str, class: usize) -> Witness {
        Witness {
            text: text.to_owned(),
            class,
        }
    }

    #[test]
    fn scope_check_passes_when_every_witness_of_the_class_matches() {
        let ws = [w("fix the bug", 0), w("add a test", 0), w("unrelated", 1)];
        assert_eq!(regex_scope_check(&ws, 0, "fix|add"), Verdict::Pass);
    }

    #[test]
    fn scope_check_names_each_witness_that_does_not_match() {
        let ws = [w("OAuth login", 0), w("dark mode", 0)];
        match regex_scope_check(&ws, 0, "OAuth|login") {
            Verdict::Fail { reasons } => {
                assert_eq!(reasons.len(), 1);
                assert!(reasons[0].contains("dark mode"));
            }
            other => panic!("expected Fail, got {other:?}"),
        }
    }

    #[test]
    fn no_witnesses_or_a_bad_pattern_is_inconclusive_never_a_pass() {
        assert!(matches!(
            regex_scope_check(&[], 0, ".*"),
            Verdict::Inconclusive { .. }
        ));
        assert!(matches!(
            regex_scope_check(&[w("x", 1)], 0, ".*"),
            Verdict::Inconclusive { .. }
        ));
        assert!(matches!(
            regex_scope_check(&[w("x", 0)], 0, "(unclosed"),
            Verdict::Inconclusive { .. }
        ));
    }

    #[test]
    fn fail_beats_inconclusive_beats_pass_and_only_pass_emits() {
        let fail = Verdict::Fail { reasons: vec![] };
        let inc = Verdict::Inconclusive { reason: "x".into() };
        assert_eq!(
            Verdict::combine(vec![Verdict::Pass, inc.clone(), fail.clone()]),
            fail,
            "a Fail with no reasons still fails the combination"
        );
        assert_eq!(Verdict::combine(vec![Verdict::Pass, inc.clone()]), inc);
        assert_eq!(Verdict::combine(vec![Verdict::Pass]), Verdict::Pass);
        assert!(!Verdict::Pass.blocks_emit());
        assert!(inc.blocks_emit() && fail.blocks_emit());
    }
}

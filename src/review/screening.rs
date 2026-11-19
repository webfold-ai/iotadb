//! The screening audit: dual-blind decisions, Cohen's kappa, third-arbiter resolution.
//!
//! A screening decision that only one person made is an opinion; a screening decision two
//! people made independently is a measurement, and the measurement has an error bar. That error
//! bar is **Cohen's kappa** — the chance-corrected agreement between the two screeners — and it
//! is recorded **per screen round**, because a title/abstract round and a full-text round are
//! different measurements and averaging them into one number would hide a bad round.
//!
//! ## What counts
//!
//! Only **blinded** decisions enter the kappa. An unblinded second opinion is not independent,
//! and counting it as if it were would inflate the agreement statistic the audit exists to
//! measure. A decision carries `blinded: bool` precisely so this can be enforced rather than
//! assumed.
//!
//! ## Disagreements
//!
//! Where the screeners disagree, a third arbiter decides. The audit records how many
//! disagreements there were, how many the arbiter resolved, and how many are still open — an
//! open disagreement is a report whose screening is not finished, and the flow counts it as
//! pending.

use std::collections::BTreeMap;

use crate::review::schema::{Decision, ScreeningDecision};
use crate::review::ReviewStore;

/// Cohen's kappa for two raters over a set of paired decisions.
///
/// `None` when the statistic is undefined: no pairs at all, or perfect chance agreement
/// (`pe == 1`, which happens when every record falls in the same marginal cell — the classic
/// "all included" or "all excluded" round). Reporting a number where there is none would be
/// worse than reporting nothing.
#[must_use]
pub fn cohens_kappa(pairs: &[(Decision, Decision)]) -> Option<f64> {
    let n = pairs.len() as f64;
    if n == 0.0 {
        return None;
    }
    let (mut both_include, mut first_include, mut second_include, mut both_exclude) =
        (0.0, 0.0, 0.0, 0.0);
    for (a, b) in pairs {
        match (a, b) {
            (Decision::Include, Decision::Include) => both_include += 1.0,
            (Decision::Include, Decision::Exclude) => first_include += 1.0,
            (Decision::Exclude, Decision::Include) => second_include += 1.0,
            (Decision::Exclude, Decision::Exclude) => both_exclude += 1.0,
        }
    }
    let observed = (both_include + both_exclude) / n;
    let expected = ((both_include + first_include) * (both_include + second_include)
        + (second_include + both_exclude) * (first_include + both_exclude))
        / (n * n);
    if (1.0 - expected).abs() < f64::EPSILON {
        return None;
    }
    Some((observed - expected) / (1.0 - expected))
}

/// How well two screeners agreed, per the conventional bands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agreement {
    /// κ ≥ 0.80 — high agreement.
    High,
    /// 0.60 ≤ κ < 0.80 — moderate agreement.
    Moderate,
    /// κ < 0.60 — low agreement.
    Low,
    /// κ is undefined.
    Undefined,
}

impl Agreement {
    /// The band a kappa falls in.
    #[must_use]
    pub fn of(kappa: Option<f64>) -> Self {
        match kappa {
            None => Agreement::Undefined,
            Some(k) if k >= 0.80 => Agreement::High,
            Some(k) if k >= 0.60 => Agreement::Moderate,
            Some(_) => Agreement::Low,
        }
    }

    /// The band's label.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Agreement::High => "high",
            Agreement::Moderate => "moderate",
            Agreement::Low => "low",
            Agreement::Undefined => "undefined",
        }
    }
}

/// The audit of one screening round.
#[derive(Clone, Debug, PartialEq)]
pub struct RoundAudit {
    /// The round.
    pub round: u32,
    /// How many blinded decision pairs were compared.
    pub pairs: usize,
    /// How many pairs agreed.
    pub agreements: usize,
    /// Cohen's kappa over the blinded pairs, when it is defined.
    pub kappa: Option<f64>,
    /// The agreement band the kappa falls in.
    pub agreement: Agreement,
    /// The reports the screeners disagreed about.
    pub disputed: Vec<String>,
    /// How many of the disputes the arbiter resolved.
    pub resolved: usize,
    /// How many of the disputes are still open.
    pub unresolved: usize,
}

impl RoundAudit {
    /// Whether every dispute in the round was arbitrated.
    #[must_use]
    pub fn is_settled(&self) -> bool {
        self.unresolved == 0
    }
}

/// The blinded decisions of one round, grouped by report and by reviewer.
fn blinded_by_reviewer(
    store: &ReviewStore,
    round: u32,
) -> BTreeMap<String, BTreeMap<String, Decision>> {
    let mut by_report: BTreeMap<String, BTreeMap<String, Decision>> = BTreeMap::new();
    for decision in store.decisions.iter().map(|(_, d)| d) {
        if decision.round != round || !decision.blinded {
            continue;
        }
        by_report
            .entry(decision.report_id.clone())
            .or_default()
            .insert(decision.reviewer.clone(), decision.decision);
    }
    by_report
}

/// The audit of one screening round.
#[must_use]
pub fn round_audit(store: &ReviewStore, round: u32) -> RoundAudit {
    let by_report = blinded_by_reviewer(store, round);
    let mut pairs: Vec<(Decision, Decision)> = Vec::new();
    let mut disputed: Vec<String> = Vec::new();
    for (report_id, decisions) in &by_report {
        let reviewers: Vec<(&String, &Decision)> = decisions.iter().collect();
        let mut report_disputed = false;
        for i in 0..reviewers.len() {
            for j in (i + 1)..reviewers.len() {
                pairs.push((*reviewers[i].1, *reviewers[j].1));
                if !reviewers[i].1.agrees_with(*reviewers[j].1) {
                    report_disputed = true;
                }
            }
        }
        if report_disputed {
            disputed.push(report_id.clone());
        }
    }
    let agreements = pairs.iter().filter(|(a, b)| a.agrees_with(*b)).count();
    let kappa = cohens_kappa(&pairs);
    let mut resolved = 0;
    let mut unresolved = 0;
    for report_id in &disputed {
        let arbitrated = store
            .arbitrations
            .iter()
            .any(|(_, a)| a.round == round && a.report_id == *report_id);
        if arbitrated {
            resolved += 1;
        } else {
            unresolved += 1;
        }
    }
    RoundAudit {
        round,
        pairs: pairs.len(),
        agreements,
        kappa,
        agreement: Agreement::of(kappa),
        disputed,
        resolved,
        unresolved,
    }
}

/// The audits of every round that has decisions.
#[must_use]
pub fn audits(store: &ReviewStore) -> Vec<RoundAudit> {
    let mut rounds: Vec<u32> = store.decisions.iter().map(|(_, d)| d.round).collect();
    rounds.sort_unstable();
    rounds.dedup();
    rounds
        .into_iter()
        .map(|round| round_audit(store, round))
        .collect()
}

/// The reports whose screening is disputed and not yet arbitrated, across every round.
#[must_use]
pub fn open_disputes(store: &ReviewStore) -> Vec<String> {
    let mut open = Vec::new();
    for audit in audits(store) {
        for report_id in &audit.disputed {
            let arbitrated = store
                .arbitrations
                .iter()
                .any(|(_, a)| a.round == audit.round && a.report_id == *report_id);
            if !arbitrated {
                open.push(report_id.clone());
            }
        }
    }
    open.sort();
    open.dedup();
    open
}

/// The screening audit as markdown — one row per round.
#[must_use]
pub fn audit_markdown(store: &ReviewStore) -> String {
    let mut out = String::new();
    out.push_str("| round | blinded pairs | agreements | Cohen's κ | agreement | disputed | arbitrated | open |\n");
    out.push_str("|---|---|---|---|---|---|---|---|\n");
    for audit in audits(store) {
        let kappa = audit
            .kappa
            .map_or_else(|| "—".to_string(), |k| format!("{k:.3}"));
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} |\n",
            audit.round,
            audit.pairs,
            audit.agreements,
            kappa,
            audit.agreement.label(),
            audit.disputed.len(),
            audit.resolved,
            audit.unresolved
        ));
    }
    if audits(store).is_empty() {
        out.push_str("| — | 0 | 0 | — | undefined | 0 | 0 | 0 |\n");
    }
    out
}

/// The decisions of one reviewer in one round, for reporting.
#[must_use]
pub fn decisions_of<'a>(
    store: &'a ReviewStore,
    round: u32,
    reviewer: &str,
) -> Vec<&'a ScreeningDecision> {
    store
        .decisions
        .iter()
        .map(|(_, d)| d)
        .filter(|d| d.round == round && d.reviewer == reviewer)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::schema::{ArbiterResolution, Protocol};

    fn store_with_decisions(decisions: Vec<ScreeningDecision>) -> ReviewStore {
        let mut store = ReviewStore::new();
        store
            .register_protocol(Protocol::new("demo", "q", "2024-01-01"))
            .unwrap();
        store.lock(1).unwrap();
        for decision in decisions {
            store.record_decision(decision).unwrap();
        }
        store
    }

    fn decision(report: &str, reviewer: &str, decision: Decision) -> ScreeningDecision {
        ScreeningDecision {
            report_id: report.into(),
            reviewer: reviewer.into(),
            round: 1,
            blinded: true,
            decision,
            reason: None,
            at_ms: 1,
        }
    }

    #[test]
    fn kappa_is_the_chance_corrected_agreement() {
        // 50 records: 20 both include, 20 both exclude, 5 each way — kappa 0.6.
        let mut pairs = Vec::new();
        for _ in 0..20 {
            pairs.push((Decision::Include, Decision::Include));
        }
        for _ in 0..20 {
            pairs.push((Decision::Exclude, Decision::Exclude));
        }
        for _ in 0..5 {
            pairs.push((Decision::Include, Decision::Exclude));
            pairs.push((Decision::Exclude, Decision::Include));
        }
        let kappa = cohens_kappa(&pairs).unwrap();
        assert!((kappa - 0.6).abs() < 1e-9, "kappa was {kappa}");
    }

    #[test]
    fn perfect_agreement_is_one_and_a_one_class_round_is_undefined() {
        let perfect = vec![
            (Decision::Include, Decision::Include),
            (Decision::Exclude, Decision::Exclude),
        ];
        assert!((cohens_kappa(&perfect).unwrap() - 1.0).abs() < 1e-9);
        let one_class = vec![
            (Decision::Include, Decision::Include),
            (Decision::Include, Decision::Include),
        ];
        assert_eq!(cohens_kappa(&one_class), None);
        assert_eq!(cohens_kappa(&[]), None);
    }

    #[test]
    fn only_blinded_decisions_count_towards_the_kappa() {
        let mut blinded = decision("r1", "a", Decision::Include);
        blinded.blinded = true;
        let mut unblinded = decision("r1", "b", Decision::Exclude);
        unblinded.blinded = false;
        let store = store_with_decisions(vec![blinded, unblinded]);
        let audit = round_audit(&store, 1);
        assert_eq!(
            audit.pairs, 0,
            "an unblinded second opinion is not an independent pair"
        );
        assert_eq!(audit.kappa, None);
    }

    #[test]
    fn a_disputed_report_is_counted_and_left_open_until_the_arbiter_resolves_it() {
        let store = store_with_decisions(vec![
            decision("r1", "a", Decision::Include),
            decision("r1", "b", Decision::Exclude),
            decision("r2", "a", Decision::Include),
            decision("r2", "b", Decision::Include),
        ]);
        let audit = round_audit(&store, 1);
        assert_eq!(audit.pairs, 2);
        assert_eq!(audit.agreements, 1);
        assert_eq!(audit.disputed, vec!["r1".to_string()]);
        assert_eq!(audit.unresolved, 1);
        assert!(!audit.is_settled());
        assert_eq!(open_disputes(&store), vec!["r1".to_string()]);
    }

    #[test]
    fn the_arbiter_closes_the_dispute_and_the_kappa_is_kept_per_round() {
        let mut store = store_with_decisions(vec![
            decision("r1", "a", Decision::Include),
            decision("r1", "b", Decision::Exclude),
            decision("r2", "a", Decision::Include),
            decision("r2", "b", Decision::Include),
        ]);
        store
            .resolve(ArbiterResolution {
                report_id: "r1".into(),
                round: 1,
                arbiter: "c".into(),
                decision: Decision::Include,
                at_ms: 3,
            })
            .unwrap();
        let audit = round_audit(&store, 1);
        assert_eq!(audit.resolved, 1);
        assert_eq!(audit.unresolved, 0);
        assert!(audit.is_settled());
        assert!(open_disputes(&store).is_empty());
        // One agreement and one disagreement out of two pairs: chance-corrected agreement is 0.
        assert_eq!(audit.kappa, Some(0.0));
        assert_eq!(audit.agreement, Agreement::Low);
    }

    #[test]
    fn two_rounds_are_two_measurements() {
        let mut decisions = vec![
            decision("r1", "a", Decision::Include),
            decision("r1", "b", Decision::Include),
            decision("r2", "a", Decision::Exclude),
            decision("r2", "b", Decision::Exclude),
        ];
        let mut store = store_with_decisions(decisions.clone());
        decisions.clear();
        for d in [
            decision("r1", "a", Decision::Exclude),
            decision("r1", "b", Decision::Exclude),
            decision("r2", "a", Decision::Include),
            decision("r2", "b", Decision::Include),
        ] {
            store
                .record_decision(ScreeningDecision { round: 2, ..d })
                .unwrap();
        }
        let audits = audits(&store);
        assert_eq!(audits.len(), 2);
        assert_eq!(audits[0].round, 1);
        assert_eq!(audits[0].agreement, Agreement::High);
        assert_eq!(audits[1].round, 2);
        assert_eq!(audits[1].agreement, Agreement::High);
    }

    #[test]
    fn a_round_with_no_decisions_has_no_kappa() {
        let store = store_with_decisions(vec![]);
        let audit = round_audit(&store, 1);
        assert_eq!(audit.pairs, 0);
        assert_eq!(audit.agreement, Agreement::Undefined);
    }
}

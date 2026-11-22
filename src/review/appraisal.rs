//! Appraisal: RoB 2 per included study, GRADE for the combined certainty.
//!
//! Two instruments, two levels of the evidence. **RoB 2** asks, for one study and one result,
//! "how much can we trust this?" — five domains, each judged, and an overall judgement derived
//! from them by [`Rob2Assessment::overall`] rather than typed in beside them. **GRADE** asks,
//! for one outcome across the body of evidence, "how sure are we?" — a certainty rating with
//! named reasons for every level taken away and every level added.
//!
//! ## The two are wired together, not merely printed together
//!
//! A study with a high risk of bias lowers the certainty of the outcome it contributes to. That
//! is the whole point of doing both: GRADE's risk-of-bias downgrade is *computed* from the RoB 2
//! assessments in the record, so a study cannot be rated "high risk" in one table and quietly
//! leave the certainty rating in another. One `High` RoB 2 judgement takes two levels off
//! (very serious risk of bias), one `SomeConcerns` takes one (serious).
//!
//! The certainty starts at **High** — the GRADE starting point for randomised evidence — and the
//! analyst's own downgrades and upgrades are applied on top, each named. A review whose
//! evidence is not randomised should say so in its own downgrade rather than have the tool
//! guess; the assumption is stated here rather than hidden in a default.

use crate::review::schema::{Certainty, DowngradeReason, Grade, Rob2Assessment, Rob2Judgement};
use crate::review::ReviewStore;

/// The GRADE starting point for randomised evidence.
pub const GRADE_START: Certainty = Certainty::High;

/// The GRADE certainty for one outcome, computed from the record.
///
/// The certainty is the start level, minus what the risk of bias in the contributing studies
/// takes away, minus one level per analyst downgrade, plus one level per analyst upgrade.
#[must_use]
pub fn grade_outcome(store: &ReviewStore, outcome: &str) -> Grade {
    let mut certainty = GRADE_START;
    let mut downgrades: Vec<DowngradeReason> = Vec::new();

    let contributing: Vec<&Rob2Assessment> = store
        .appraisals
        .iter()
        .map(|(_, a)| a)
        .filter(|a| a.outcome == outcome)
        .collect();
    let mut rob_levels: u8 = 0;
    for assessment in &contributing {
        match assessment.overall() {
            Rob2Judgement::High => rob_levels += 2,
            Rob2Judgement::SomeConcerns => rob_levels += 1,
            Rob2Judgement::Low => {}
        }
    }
    if rob_levels > 0 {
        downgrades.push(DowngradeReason::RiskOfBias);
        certainty = certainty.downgrade(rob_levels);
    }

    // The analyst's own judgements, when the record already carries a rating for this outcome.
    let recorded = store.grades.get(&outcome.to_string());
    let (analyst_downgrades, analyst_upgrades) = match recorded {
        Some(grade) => (grade.downgrades.clone(), grade.upgrades.clone()),
        None => (Vec::new(), Vec::new()),
    };
    for reason in &analyst_downgrades {
        if *reason != DowngradeReason::RiskOfBias {
            downgrades.push(*reason);
            certainty = certainty.downgrade(1);
        }
    }
    for _reason in &analyst_upgrades {
        certainty = certainty.upgrade(1);
    }

    Grade {
        outcome: outcome.to_string(),
        certainty,
        downgrades,
        upgrades: analyst_upgrades,
    }
}

/// The GRADE ratings for every outcome the record appraises.
#[must_use]
pub fn grades(store: &ReviewStore) -> Vec<Grade> {
    let mut outcomes: Vec<String> = store
        .appraisals
        .iter()
        .map(|(_, a)| a.outcome.clone())
        .collect();
    outcomes.sort();
    outcomes.dedup();
    outcomes.iter().map(|o| grade_outcome(store, o)).collect()
}

/// The RoB 2 assessments, ordered by study.
#[must_use]
pub fn assessments(store: &ReviewStore) -> Vec<Rob2Assessment> {
    let mut out: Vec<Rob2Assessment> = store.appraisals.iter().map(|(_, a)| a.clone()).collect();
    out.sort_by(|a, b| (&a.study_id, &a.outcome).cmp(&(&b.study_id, &b.outcome)));
    out
}

/// The appraisal as markdown: one table for the studies, one for the certainty.
#[must_use]
pub fn appraisal_markdown(store: &ReviewStore) -> String {
    let mut out = String::new();
    out.push_str("| study | outcome | D1 | D2 | D3 | D4 | D5 | overall |\n|---|---|---|---|---|---|---|---|\n");
    for assessment in assessments(store) {
        let cells: Vec<String> = crate::review::schema::ROB2_DOMAINS
            .iter()
            .map(|id| {
                assessment
                    .domain(id)
                    .map_or_else(|| "—".to_string(), |d| d.judgement.label().to_string())
            })
            .collect();
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            assessment.study_id,
            assessment.outcome,
            cells.join(" | "),
            assessment.overall().label()
        ));
    }
    if assessments(store).is_empty() {
        out.push_str("| — | — | — | — | — | — | — | — |\n");
    }
    out.push_str("\n| outcome | certainty | downgrades |\n|---|---|---|\n");
    for grade in grades(store) {
        let reasons: Vec<String> = grade
            .downgrades
            .iter()
            .map(|d| d.label().to_string())
            .collect();
        out.push_str(&format!(
            "| {} | {} | {} |\n",
            grade.outcome,
            grade.certainty.key(),
            if reasons.is_empty() {
                "—".to_string()
            } else {
                reasons.join(", ")
            }
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::schema::{Protocol, Rob2Domain};

    fn store() -> ReviewStore {
        let mut store = ReviewStore::new();
        store
            .register_protocol(Protocol::new("demo", "q", "2024-01-01"))
            .unwrap();
        store.lock(1).unwrap();
        store
    }

    fn assessment(study: &str, outcome: &str, judgements: [Rob2Judgement; 5]) -> Rob2Assessment {
        Rob2Assessment {
            study_id: study.into(),
            outcome: outcome.into(),
            domains: judgements
                .iter()
                .enumerate()
                .map(|(i, j)| Rob2Domain {
                    id: crate::review::schema::ROB2_DOMAINS[i].to_string(),
                    judgement: *j,
                    note: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn a_high_risk_study_lowers_the_certainty() {
        let mut store = store();
        store
            .add_appraisal(assessment(
                "s1",
                "mortality",
                [
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                    Rob2Judgement::High,
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                ],
            ))
            .unwrap();
        let grade = grade_outcome(&store, "mortality");
        assert_eq!(
            grade.certainty,
            Certainty::Low,
            "very serious risk of bias takes two levels"
        );
        assert!(grade.downgrades.contains(&DowngradeReason::RiskOfBias));
    }

    #[test]
    fn some_concerns_take_one_level_and_low_risk_takes_none() {
        let mut concerns = store();
        concerns
            .add_appraisal(assessment(
                "s1",
                "mortality",
                [
                    Rob2Judgement::Low,
                    Rob2Judgement::SomeConcerns,
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                ],
            ))
            .unwrap();
        assert_eq!(
            grade_outcome(&concerns, "mortality").certainty,
            Certainty::Moderate
        );

        let mut clean = store();
        clean
            .add_appraisal(assessment(
                "s2",
                "mortality",
                [
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                ],
            ))
            .unwrap();
        let grade = grade_outcome(&clean, "mortality");
        assert_eq!(grade.certainty, Certainty::High);
        assert!(grade.downgrades.is_empty());
    }

    #[test]
    fn the_worst_study_sets_the_floor_for_the_outcome() {
        let mut store = store();
        store
            .add_appraisal(assessment(
                "s1",
                "mortality",
                [
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                    Rob2Judgement::Low,
                ],
            ))
            .unwrap();
        store
            .add_appraisal(assessment(
                "s2",
                "mortality",
                [
                    Rob2Judgement::High,
                    Rob2Judgement::High,
                    Rob2Judgement::High,
                    Rob2Judgement::High,
                    Rob2Judgement::High,
                ],
            ))
            .unwrap();
        assert_eq!(grade_outcome(&store, "mortality").certainty, Certainty::Low);
    }

    #[test]
    fn the_analysts_own_downgrades_and_upgrades_are_applied_and_named() {
        let mut store = store();
        store
            .add_grade(Grade {
                outcome: "mortality".into(),
                certainty: Certainty::High,
                downgrades: vec![DowngradeReason::Imprecision],
                upgrades: vec![],
            })
            .unwrap();
        let grade = grade_outcome(&store, "mortality");
        assert_eq!(grade.certainty, Certainty::Moderate);
        assert!(grade.downgrades.contains(&DowngradeReason::Imprecision));
    }
}

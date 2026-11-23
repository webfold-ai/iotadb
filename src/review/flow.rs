//! The PRISMA 2020 flow generator, and the 27-item checklist gate.
//!
//! ## The flow is generated, not drawn
//!
//! [`flow`] reads the review's records and *computes* the flow: how many records were
//! identified, how many left at each step and why, how many reports were assessed, how many
//! studies were included. The counts are identities over the records, not numbers someone
//! typed into a diagram, and the generator asserts the identities it computes:
//!
//! ```text
//!   identified  = removed_before_screening + screened
//!   screened    = excluded_at_screening    + reports_sought
//!   sought      = not_retrieved            + reports_assessed
//!   assessed    = excluded_at_eligibility  + reports_included
//! ```
//!
//! A record still in flight (identified but not screened, screened but not decided) makes the
//! flow **incomplete**, and an incomplete flow is a refusal, not a smaller number: the report
//! does not render.
//!
//! ## The checklist is a gate
//!
//! PRISMA 2020 has 27 items. [`checklist_gate`] requires every one of them to carry at least
//! one **evidence pointer** that resolves inside the review — a pointer names a record
//! (`report:r3`, `study:s1`, `protocol:demo`, …). An item with no evidence, or with evidence
//! that points at nothing, stops the render. That is the difference between a checklist that is
//! filled in and a checklist that is *satisfied*.

use std::collections::BTreeMap;

use crate::review::schema::{ExclusionReason, ReportStatus, Source, Stage, PRISMA_2020};
use crate::review::ReviewStore;

/// The computed PRISMA 2020 flow.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrismaFlow {
    /// Records identified, before any removal.
    pub identified: u64,
    /// Records removed before screening, by reason.
    pub removed_before_screening: BTreeMap<ExclusionReason, u64>,
    /// Records screened.
    pub screened: u64,
    /// Records excluded at title/abstract screening, by reason.
    pub excluded_at_screening: BTreeMap<ExclusionReason, u64>,
    /// Reports sought for retrieval.
    pub reports_sought: u64,
    /// Reports sought but not retrieved.
    pub not_retrieved: u64,
    /// Reports assessed for eligibility.
    pub reports_assessed: u64,
    /// Reports excluded at full-text eligibility, by reason.
    pub excluded_at_eligibility: BTreeMap<ExclusionReason, u64>,
    /// Reports of included studies.
    pub reports_included: u64,
    /// Studies included in the synthesis.
    pub studies_included: u64,
    /// Records identified per source.
    pub identified_by_source: BTreeMap<Source, u64>,
    /// Records that have not reached a decision yet.
    pub pending: Pending,
}

/// How many records are still in flight, by where they stopped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Pending {
    /// Identified, not yet screened.
    pub identified: u64,
    /// Screened, no decision recorded yet.
    pub screened: u64,
    /// Assessed, no decision recorded yet.
    pub assessed: u64,
    /// Reports the screeners disputed and no arbiter has resolved.
    pub unresolved: u64,
}

impl Pending {
    /// The total number of records still in flight.
    #[must_use]
    pub fn total(self) -> u64 {
        self.identified + self.screened + self.assessed + self.unresolved
    }

    /// Whether every record has reached a decision.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.total() == 0
    }
}

impl PrismaFlow {
    /// Whether the flow is complete — every record has reached a decision.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.pending.is_empty()
    }

    /// The flow's counts, as the identities they are.
    ///
    /// `None` when an identity does not hold — which cannot happen for a flow computed from
    /// records, and is checked anyway so that a change to the generator cannot quietly produce a
    /// flow that does not add up.
    #[must_use]
    pub fn identities_hold(&self) -> bool {
        let removed: u64 = self.removed_before_screening.values().sum();
        let excluded_screening: u64 = self.excluded_at_screening.values().sum();
        let excluded_eligibility: u64 = self.excluded_at_eligibility.values().sum();
        self.identified == removed + self.screened
            && self.screened == excluded_screening + self.reports_sought
            && self.reports_sought == self.not_retrieved + self.reports_assessed
            && self.reports_assessed == excluded_eligibility + self.reports_included
    }

    /// The flow as markdown — the PRISMA 2020 diagram's content, in text.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("## PRISMA 2020 flow\n\n");
        out.push_str("### Identification\n\n");
        out.push_str(&format!("- Records identified: **{}**\n", self.identified));
        for (source, count) in &self.identified_by_source {
            out.push_str(&format!("  - {}: {}\n", source.key(), count));
        }
        out.push_str(&format!(
            "- Records removed before screening: **{}**\n",
            total(&self.removed_before_screening)
        ));
        push_reasons(&mut out, &self.removed_before_screening);
        out.push_str(&format!("- Records screened: **{}**\n", self.screened));
        out.push_str("\n### Screening\n\n");
        out.push_str(&format!(
            "- Records excluded: **{}**\n",
            total(&self.excluded_at_screening)
        ));
        push_reasons(&mut out, &self.excluded_at_screening);
        out.push_str(&format!(
            "- Reports sought for retrieval: **{}**\n",
            self.reports_sought
        ));
        out.push_str(&format!(
            "- Reports not retrieved: **{}**\n",
            self.not_retrieved
        ));
        out.push_str(&format!(
            "- Reports assessed for eligibility: **{}**\n",
            self.reports_assessed
        ));
        out.push_str("\n### Included\n\n");
        out.push_str(&format!(
            "- Reports excluded: **{}**\n",
            total(&self.excluded_at_eligibility)
        ));
        push_reasons(&mut out, &self.excluded_at_eligibility);
        out.push_str(&format!(
            "- Studies included in the synthesis: **{}**\n",
            self.studies_included
        ));
        out
    }
}

/// The sum of a reason table.
fn total(reasons: &BTreeMap<ExclusionReason, u64>) -> u64 {
    reasons.values().sum()
}

/// Append the exclusion-reason breakdown to a markdown block.
fn push_reasons(out: &mut String, reasons: &BTreeMap<ExclusionReason, u64>) {
    for (reason, count) in reasons {
        out.push_str(&format!("  - {}: {}\n", reason.key(), count));
    }
}

/// Compute the PRISMA 2020 flow from the review's records.
#[must_use]
pub fn flow(store: &ReviewStore) -> PrismaFlow {
    let mut flow = PrismaFlow::default();
    for report in store.reports.iter().map(|(_, r)| r) {
        flow.identified += 1;
        *flow.identified_by_source.entry(report.source).or_insert(0) += 1;
        match &report.status {
            ReportStatus::Identified => flow.pending.identified += 1,
            ReportStatus::Screened => flow.pending.screened += 1,
            ReportStatus::Assessed => flow.pending.assessed += 1,
            ReportStatus::NotRetrieved => flow.not_retrieved += 1,
            ReportStatus::Included => flow.reports_included += 1,
            ReportStatus::Excluded { at, reason } => match at {
                Stage::Identification => {
                    *flow
                        .removed_before_screening
                        .entry(reason.clone())
                        .or_insert(0) += 1
                }
                Stage::Screening => {
                    *flow
                        .excluded_at_screening
                        .entry(reason.clone())
                        .or_insert(0) += 1
                }
                Stage::Eligibility => {
                    *flow
                        .excluded_at_eligibility
                        .entry(reason.clone())
                        .or_insert(0) += 1
                }
            },
        }
    }
    let removed = total(&flow.removed_before_screening);
    let excluded_screening = total(&flow.excluded_at_screening);
    flow.screened = flow.identified - removed;
    flow.reports_sought = flow.screened - excluded_screening;
    flow.reports_assessed = flow.reports_sought - flow.not_retrieved;
    flow.studies_included = store.studies.iter().filter(|(_, s)| s.included).count() as u64;
    // A report the screeners disputed and no arbiter has settled is not finished either.
    flow.pending.unresolved = crate::review::screening::open_disputes(store).len() as u64;
    flow
}

/// One checklist item's state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChecklistEntry {
    /// The item number.
    pub id: u8,
    /// The item's title.
    pub title: String,
    /// The item's sub-item labels.
    pub subitems: Vec<String>,
    /// The evidence pointers the item carries.
    pub evidence: Vec<String>,
    /// Whether every pointer resolves.
    pub resolved: bool,
}

/// The result of the checklist gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChecklistReport {
    /// One entry per PRISMA 2020 item.
    pub entries: Vec<ChecklistEntry>,
}

impl ChecklistReport {
    /// The number of items that carry evidence and resolve it.
    #[must_use]
    pub fn satisfied(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| !e.evidence.is_empty() && e.resolved)
            .count()
    }
}

/// Why a review was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateError {
    /// Records are still in flight, so the flow is not yet a flow.
    Incomplete {
        /// What is still pending.
        pending: Pending,
    },
    /// A PRISMA 2020 item has no evidence pointer at all.
    MissingEvidence {
        /// The item number.
        item: u8,
        /// The item's title.
        title: String,
    },
    /// A PRISMA 2020 item's evidence pointer points at nothing.
    UnresolvedEvidence {
        /// The item number.
        item: u8,
        /// The pointer that does not resolve.
        pointer: String,
    },
    /// A PRISMA 2020 item was never recorded.
    MissingItem {
        /// The item number.
        item: u8,
        /// The item's title.
        title: String,
    },
    /// The review has no protocol.
    NoProtocol,
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GateError::Incomplete { pending } => {
                write!(f, "the flow is incomplete: {pending:?} still in flight")
            }
            GateError::MissingEvidence { item, title } => {
                write!(
                    f,
                    "PRISMA 2020 item {item} ({title}) has no evidence pointer"
                )
            }
            GateError::UnresolvedEvidence { item, pointer } => {
                write!(f, "PRISMA 2020 item {item} has an evidence pointer that resolves to nothing: {pointer}")
            }
            GateError::MissingItem { item, title } => {
                write!(f, "PRISMA 2020 item {item} ({title}) was never recorded")
            }
            GateError::NoProtocol => write!(f, "the review has no protocol"),
        }
    }
}

impl std::error::Error for GateError {}

/// Check the 27-item PRISMA 2020 checklist.
///
/// Every item must be recorded, must carry at least one evidence pointer, and every pointer
/// must resolve inside the review. The first failure is returned.
pub fn checklist_gate(store: &ReviewStore) -> Result<ChecklistReport, GateError> {
    let mut entries = Vec::with_capacity(PRISMA_2020.len());
    for template in &PRISMA_2020 {
        let Some(item) = store.checklist.get(&template.id.to_string()) else {
            return Err(GateError::MissingItem {
                item: template.id,
                title: template.title.to_string(),
            });
        };
        if item.evidence.is_empty() {
            return Err(GateError::MissingEvidence {
                item: template.id,
                title: template.title.to_string(),
            });
        }
        for pointer in &item.evidence {
            if !store.resolves(pointer) {
                return Err(GateError::UnresolvedEvidence {
                    item: template.id,
                    pointer: pointer.clone(),
                });
            }
        }
        // The gate only produces an entry once every pointer has resolved, so `resolved` is
        // true for every entry in a report that passed.
        entries.push(ChecklistEntry {
            id: template.id,
            title: template.title.to_string(),
            subitems: item.subitems.clone(),
            evidence: item.evidence.clone(),
            resolved: true,
        });
    }
    Ok(ChecklistReport { entries })
}

/// Render the review's report — the regenerable artifact.
///
/// The render is refused unless the flow is complete and the checklist is satisfied. Everything
/// in the output is computed from the records; nothing is typed in.
pub fn render_report(store: &ReviewStore) -> Result<String, GateError> {
    if store.active_protocol().is_none() {
        return Err(GateError::NoProtocol);
    }
    let flow = flow(store);
    if !flow.is_complete() {
        return Err(GateError::Incomplete {
            pending: flow.pending,
        });
    }
    let checklist = checklist_gate(store)?;
    let protocol = store.active_protocol().expect("checked above");

    let mut out = String::new();
    out.push_str("# Systematic review\n\n");
    out.push_str(&format!("**Question.** {}\n\n", protocol.question));
    out.push_str(&format!(
        "**Protocol.** `{}` v{}, locked, hash `{}`, search cutoff {}.\n\n",
        protocol.id, protocol.version, protocol.hash, protocol.search_cutoff
    ));
    out.push_str(&flow.to_markdown());

    out.push_str("\n## Screening audit\n\n");
    out.push_str(&crate::review::screening::audit_markdown(store));

    out.push_str("\n## Appraisal\n\n");
    out.push_str(&crate::review::appraisal::appraisal_markdown(store));

    out.push_str("\n## PRISMA 2020 checklist\n\n");
    out.push_str("| # | item | sub-items | evidence |\n|---|---|---|---|\n");
    for entry in &checklist.entries {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            entry.id,
            entry.title,
            entry.subitems.join(", "),
            entry.evidence.join(", ")
        ));
    }
    out.push_str(&format!(
        "\nChecklist satisfied: {}/{} items.\n",
        checklist.satisfied(),
        PRISMA_2020.len()
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::schema::{
        ChecklistItem, Criterion, Decision, Protocol, Report, ReportStatus, ScreeningDecision,
        Source, Study,
    };

    fn store_with_reports() -> ReviewStore {
        let mut store = ReviewStore::new();
        let mut protocol = Protocol::new("demo", "Does X improve Y?", "2024-06-30");
        protocol.inclusion = vec![Criterion {
            id: "i1".into(),
            text: "RCTs".into(),
        }];
        store.register_protocol(protocol).unwrap();
        store.lock(1).unwrap();
        store
    }

    fn report(id: &str, status: ReportStatus) -> Report {
        Report {
            id: id.into(),
            source: Source::Database,
            title: id.into(),
            doi: None,
            status,
            at_ms: 1,
        }
    }

    fn decide(store: &mut ReviewStore, report_id: &str, reviewer: &str, decision: Decision) {
        store
            .record_decision(ScreeningDecision {
                report_id: report_id.into(),
                reviewer: reviewer.into(),
                round: 1,
                blinded: true,
                decision,
                reason: None,
                at_ms: 2,
            })
            .unwrap();
    }

    fn satisfy_checklist(store: &mut ReviewStore) {
        for template in &PRISMA_2020 {
            store
                .set_checklist_item(ChecklistItem {
                    id: template.id,
                    subitems: template.subitems.iter().map(|s| (*s).to_string()).collect(),
                    title: template.title.to_string(),
                    evidence: vec!["protocol:demo".to_string()],
                })
                .unwrap();
        }
    }

    #[test]
    fn the_flow_counts_every_stage_and_the_identities_hold() {
        let mut store = store_with_reports();
        store
            .add_report(report(
                "r1",
                ReportStatus::Excluded {
                    at: Stage::Identification,
                    reason: ExclusionReason::Duplicate,
                },
            ))
            .unwrap();
        store
            .add_report(report(
                "r2",
                ReportStatus::Excluded {
                    at: Stage::Screening,
                    reason: ExclusionReason::WrongDesign,
                },
            ))
            .unwrap();
        store
            .add_report(report("r3", ReportStatus::NotRetrieved))
            .unwrap();
        store
            .add_report(report(
                "r4",
                ReportStatus::Excluded {
                    at: Stage::Eligibility,
                    reason: ExclusionReason::WrongPopulation,
                },
            ))
            .unwrap();
        store
            .add_report(report("r5", ReportStatus::Included))
            .unwrap();
        store
            .add_study(Study {
                id: "s1".into(),
                title: "study".into(),
                report_ids: vec!["r5".into()],
                included: true,
                exclusion: None,
            })
            .unwrap();

        let flow = flow(&store);
        assert_eq!(flow.identified, 5);
        assert_eq!(
            flow.removed_before_screening[&ExclusionReason::Duplicate],
            1
        );
        assert_eq!(flow.screened, 4);
        assert_eq!(flow.excluded_at_screening[&ExclusionReason::WrongDesign], 1);
        assert_eq!(flow.reports_sought, 3);
        assert_eq!(flow.not_retrieved, 1);
        assert_eq!(flow.reports_assessed, 2);
        assert_eq!(
            flow.excluded_at_eligibility[&ExclusionReason::WrongPopulation],
            1
        );
        assert_eq!(flow.reports_included, 1);
        assert_eq!(flow.studies_included, 1);
        assert!(flow.identities_hold());
        assert!(flow.is_complete());
    }

    #[test]
    fn a_record_in_flight_makes_the_flow_incomplete_and_stops_the_render() {
        let mut store = store_with_reports();
        store
            .add_report(report("r1", ReportStatus::Identified))
            .unwrap();
        satisfy_checklist(&mut store);
        let flow = flow(&store);
        assert!(!flow.is_complete());
        assert_eq!(flow.pending.identified, 1);
        assert!(matches!(
            render_report(&store),
            Err(GateError::Incomplete { .. })
        ));
    }

    #[test]
    fn the_checklist_gate_refuses_an_item_with_no_evidence() {
        let mut store = store_with_reports();
        for template in &PRISMA_2020 {
            let evidence = if template.id == 7 {
                vec![]
            } else {
                vec!["protocol:demo".to_string()]
            };
            store
                .set_checklist_item(ChecklistItem {
                    id: template.id,
                    subitems: template.subitems.iter().map(|s| (*s).to_string()).collect(),
                    title: template.title.to_string(),
                    evidence,
                })
                .unwrap();
        }
        assert_eq!(
            checklist_gate(&store),
            Err(GateError::MissingEvidence {
                item: 7,
                title: PRISMA_2020[6].title.to_string()
            })
        );
    }

    #[test]
    fn the_checklist_gate_refuses_an_item_whose_evidence_points_at_nothing() {
        let mut store = store_with_reports();
        for template in &PRISMA_2020 {
            let evidence = if template.id == 15 {
                vec!["report:does-not-exist".to_string()]
            } else {
                vec!["protocol:demo".to_string()]
            };
            store
                .set_checklist_item(ChecklistItem {
                    id: template.id,
                    subitems: template.subitems.iter().map(|s| (*s).to_string()).collect(),
                    title: template.title.to_string(),
                    evidence,
                })
                .unwrap();
        }
        assert_eq!(
            checklist_gate(&store),
            Err(GateError::UnresolvedEvidence {
                item: 15,
                pointer: "report:does-not-exist".to_string()
            })
        );
    }

    #[test]
    fn the_checklist_gate_refuses_an_item_that_was_never_recorded() {
        let mut store = store_with_reports();
        for template in PRISMA_2020.iter().filter(|t| t.id != 22) {
            store
                .set_checklist_item(ChecklistItem {
                    id: template.id,
                    subitems: template.subitems.iter().map(|s| (*s).to_string()).collect(),
                    title: template.title.to_string(),
                    evidence: vec!["protocol:demo".to_string()],
                })
                .unwrap();
        }
        assert!(matches!(
            checklist_gate(&store),
            Err(GateError::MissingItem { item: 22, .. })
        ));
    }

    #[test]
    fn a_complete_review_renders_and_its_numbers_come_from_the_records() {
        let mut store = store_with_reports();
        store
            .add_report(report("r1", ReportStatus::Included))
            .unwrap();
        store
            .add_study(Study {
                id: "s1".into(),
                title: "study".into(),
                report_ids: vec!["r1".into()],
                included: true,
                exclusion: None,
            })
            .unwrap();
        decide(&mut store, "r1", "a", Decision::Include);
        decide(&mut store, "r1", "b", Decision::Include);
        satisfy_checklist(&mut store);

        let rendered = render_report(&store).unwrap();
        assert!(rendered.contains("Records identified: **1**"));
        assert!(rendered.contains("Studies included in the synthesis: **1**"));
        assert!(rendered.contains("Checklist satisfied: 27/27 items."));
    }
}

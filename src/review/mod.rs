//! The review layer: a PRISMA 2020 review as a **regenerable artifact**.
//!
//! Nothing here draws a flow diagram. A flow diagram is a picture of a count; this module keeps
//! the *records* the counts come from, and the picture is a projection of them. Replay the
//! record stream and you get the same review back — which is what makes the evidence trail
//! auditable instead of decorative.
//!
//! ## The shape
//!
//! ```text
//!   ReviewStore   ── the projection (tables) + the append-only record stream
//!        │
//!        ├── protocol.rs   pre-registration: hash, lock, version
//!        ├── flow.rs       the PRISMA flow generator + the 27-item checklist gate
//!        ├── screening.rs  dual-blind screening: Cohen's kappa, third-arbiter resolution
//!        ├── appraisal.rs  RoB 2 per study, GRADE per outcome
//!        ├── citation.rs   the citation gate: fail closed against Semantic Scholar
//!        └── log.rs        durability: the `.chain` digest column, Lorelake commit/append,
//!                          artifact, seal_to_dir / load_from_dir
//! ```
//!
//! ## Where the records live
//!
//! In **iotadb**, and only in iotadb: the stream is committed to a [`crate::Lorelake`] ref
//! through [`Lorelake::commit_indexed`] / [`Lorelake::append_indexed`] with a
//! [`crate::IndexInput::time`] zone map over the record timestamps, and the report artifact is
//! read back with [`Lorelake::artifact`]. The tables in [`ReviewStore`] are the **projection**,
//! the same relationship `Lorelake`'s own row/edge/posting faces have to their chunks — they
//! are not a second store, and they are rebuilt from the stream by [`ReviewStore::replay`].
//!
//! The `.chain` digest convention from the intent agent's `artifacts/` directory is the
//! integrity column: the digest chain over the committed record lines, exactly as
//! `intent-agent`'s event log computes it (`head' = sha256(head ‖ '\n' ‖ line)`), so a dropped
//! or rewritten record is detectable rather than merely absent.

pub mod appraisal;
pub mod citation;
pub mod decision;
pub mod flow;
pub mod log;
pub mod pdf;
pub mod png;
pub mod protocol;
pub mod schema;
pub mod screening;
pub mod writeup;

#[cfg(test)]
mod pipeline_tests;

use wirefold::Table;

use crate::experiment::ArtifactRef;
use crate::review::protocol::{ensure_locked, lock_protocol, new_version, ProtocolError};
use crate::review::schema::{
    ArbiterResolution, ChecklistItem, Grade, Protocol, RecordKind, Report, ReviewRecord,
    Rob2Assessment, ScreeningDecision, Study,
};

/// The projection of the review's record stream, plus the stream itself.
///
/// The stream is the source of truth; the tables are what a query reads. Every mutation appends
/// to the stream **and** updates the projection, and [`ReviewStore::replay`] rebuilds the
/// projection from the stream alone — a test asserts the two agree, so the projection can never
/// drift into being a second store.
#[derive(Clone)]
pub struct ReviewStore {
    /// The append-only record stream. Its records are the review.
    pub log: crate::Log<ReviewRecord>,
    /// Every protocol version, keyed `"<id>@v<version>"`.
    pub protocols: Table<String, Protocol>,
    /// The reports (documents), keyed by id.
    pub reports: Table<String, Report>,
    /// The studies, keyed by id.
    pub studies: Table<String, Study>,
    /// The screening decisions, keyed `"<round>:<reviewer>:<report_id>"`.
    pub decisions: Table<String, ScreeningDecision>,
    /// The arbiter resolutions, keyed `"<round>:<report_id>"`.
    pub arbitrations: Table<String, ArbiterResolution>,
    /// The risk-of-bias assessments, keyed by study id.
    pub appraisals: Table<String, Rob2Assessment>,
    /// The certainty ratings, keyed by outcome.
    pub grades: Table<String, Grade>,
    /// The references, keyed by citation key.
    pub references: Table<String, crate::review::schema::Reference>,
    /// The checklist items, keyed by item number.
    pub checklist: Table<String, ChecklistItem>,
    /// The artifacts, keyed by name; the `hash` is the `.chain` digest of the artifact's records.
    pub artifacts: Table<String, ArtifactRef>,
    /// The decision-endpoint runs, keyed by run id.
    pub decision_runs: Table<String, crate::review::decision::DecisionRun>,
    /// The typed answers, keyed by `"<run>:<question_id>"`.
    pub typed_decisions: Table<String, crate::review::decision::TypedDecision>,
    /// The id of the protocol this review is running under.
    active_protocol: Option<String>,
    /// The next stream position.
    next_seq: u64,
}

/// Why a store operation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// The protocol operation was refused.
    Protocol(ProtocolError),
    /// A record with the same id already exists.
    Duplicate {
        /// The kind of record.
        kind: &'static str,
        /// The id that collided.
        id: String,
    },
    /// The review has no protocol yet.
    NoProtocol,
    /// The record named a protocol that does not exist.
    UnknownProtocol {
        /// The protocol id.
        id: String,
    },
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Protocol(e) => write!(f, "{e}"),
            StoreError::Duplicate { kind, id } => write!(f, "{kind} {id} already exists"),
            StoreError::NoProtocol => write!(f, "the review has no protocol"),
            StoreError::UnknownProtocol { id } => write!(f, "unknown protocol {id}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<ProtocolError> for StoreError {
    fn from(e: ProtocolError) -> Self {
        StoreError::Protocol(e)
    }
}

impl Default for ReviewStore {
    fn default() -> Self {
        ReviewStore {
            log: crate::Log::new(),
            protocols: Table::new(),
            reports: Table::new(),
            studies: Table::new(),
            decisions: Table::new(),
            arbitrations: Table::new(),
            appraisals: Table::new(),
            grades: Table::new(),
            references: Table::new(),
            checklist: Table::new(),
            artifacts: Table::new(),
            decision_runs: Table::new(),
            typed_decisions: Table::new(),
            active_protocol: None,
            next_seq: 0,
        }
    }
}

impl std::fmt::Debug for ReviewStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReviewStore")
            .field("records", &self.log.len())
            .field("reports", &self.reports.iter().count())
            .field("studies", &self.studies.iter().count())
            .field("active_protocol", &self.active_protocol)
            .finish()
    }
}

impl ReviewStore {
    /// An empty review.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The store's record stream, in order.
    #[must_use]
    pub fn records(&self) -> &[ReviewRecord] {
        self.log.as_slice()
    }

    /// The protocol this review is running under — the latest version of the active id.
    #[must_use]
    pub fn active_protocol(&self) -> Option<&Protocol> {
        let id = self.active_protocol.as_ref()?;
        self.protocols
            .iter()
            .filter(|(_, p)| p.id == *id)
            .max_by_key(|(_, p)| p.version)
            .map(|(_, p)| p)
    }

    /// Register a protocol version. The protocol must be unlocked: registration is the *offer*,
    /// and [`ReviewStore::lock`] is the commitment.
    pub fn register_protocol(&mut self, protocol: Protocol) -> Result<String, StoreError> {
        if protocol.locked {
            return Err(StoreError::Protocol(ProtocolError::AlreadyLocked {
                id: protocol.id.clone(),
                version: protocol.version,
            }));
        }
        let id = protocol.id.clone();
        let key = protocol_key(&protocol);
        self.protocols.put(key, protocol.clone());
        self.active_protocol = Some(id.clone());
        self.push_record(RecordKind::Protocol(protocol));
        Ok(id)
    }

    /// Lock the active protocol and record the locked version.
    ///
    /// This is the moment the protocol stops being an intention and becomes a commitment. From
    /// here a change is a new version.
    pub fn lock(&mut self, at_ms: u64) -> Result<String, StoreError> {
        let mut protocol = self
            .active_protocol()
            .cloned()
            .ok_or(StoreError::NoProtocol)?;
        let hash = lock_protocol(&mut protocol, at_ms)?;
        let key = protocol_key(&protocol);
        self.protocols.put(key, protocol.clone());
        self.push_record(RecordKind::Protocol(protocol));
        Ok(hash)
    }

    /// Start the next version of the active protocol.
    ///
    /// The locked version stays in the record; the new one is registered unlocked and becomes
    /// the active protocol. A version bump is a *new* protocol, never an edit of the old one.
    pub fn next_protocol_version(&mut self) -> Result<Protocol, StoreError> {
        let previous = self
            .active_protocol()
            .cloned()
            .ok_or(StoreError::NoProtocol)?;
        let next = new_version(&previous);
        self.register_protocol(next.clone())?;
        Ok(next)
    }

    /// Add a report.
    pub fn add_report(&mut self, report: Report) -> Result<(), StoreError> {
        if self.reports.contains_key(&report.id) {
            return Err(StoreError::Duplicate {
                kind: "report",
                id: report.id.clone(),
            });
        }
        self.reports.put(report.id.clone(), report.clone());
        self.push_record(RecordKind::Report(report));
        Ok(())
    }

    /// Add a study.
    pub fn add_study(&mut self, study: Study) -> Result<(), StoreError> {
        if self.studies.contains_key(&study.id) {
            return Err(StoreError::Duplicate {
                kind: "study",
                id: study.id.clone(),
            });
        }
        self.studies.put(study.id.clone(), study.clone());
        self.push_record(RecordKind::Study(study));
        Ok(())
    }

    /// Record a screening decision.
    ///
    /// Refused while the protocol is unlocked: a screening record that exists before the
    /// pre-registration is exactly the thing pre-registration is for.
    pub fn record_decision(&mut self, decision: ScreeningDecision) -> Result<(), StoreError> {
        let protocol = self.active_protocol().ok_or(StoreError::NoProtocol)?;
        ensure_locked(protocol)?;
        let key = decision_key(&decision);
        if self.decisions.contains_key(&key) {
            return Err(StoreError::Duplicate {
                kind: "decision",
                id: key,
            });
        }
        self.decisions.put(key, decision.clone());
        self.push_record(RecordKind::Decision(decision));
        Ok(())
    }

    /// Record a third-arbiter resolution.
    pub fn resolve(&mut self, resolution: ArbiterResolution) -> Result<(), StoreError> {
        let protocol = self.active_protocol().ok_or(StoreError::NoProtocol)?;
        ensure_locked(protocol)?;
        let key = arbitration_key(&resolution);
        if self.arbitrations.contains_key(&key) {
            return Err(StoreError::Duplicate {
                kind: "arbitration",
                id: key,
            });
        }
        self.arbitrations.put(key, resolution.clone());
        self.push_record(RecordKind::Arbitration(resolution));
        Ok(())
    }

    /// Add a risk-of-bias assessment.
    pub fn add_appraisal(&mut self, assessment: Rob2Assessment) -> Result<(), StoreError> {
        let key = format!("{}::{}", assessment.study_id, assessment.outcome);
        self.appraisals.put(key, assessment.clone());
        self.push_record(RecordKind::Appraisal(assessment));
        Ok(())
    }

    /// Add a certainty rating.
    pub fn add_grade(&mut self, grade: Grade) -> Result<(), StoreError> {
        let key = grade.outcome.clone();
        self.grades.put(key, grade.clone());
        self.push_record(RecordKind::Grade(grade));
        Ok(())
    }

    /// Add a reference.
    pub fn add_reference(
        &mut self,
        reference: crate::review::schema::Reference,
    ) -> Result<(), StoreError> {
        let key = reference.key.clone();
        if self.references.contains_key(&key) {
            return Err(StoreError::Duplicate {
                kind: "reference",
                id: key,
            });
        }
        self.references.put(key, reference.clone());
        self.push_record(RecordKind::Reference(reference));
        Ok(())
    }

    /// Set a checklist item's evidence.
    pub fn set_checklist_item(&mut self, item: ChecklistItem) -> Result<(), StoreError> {
        let key = item.id.to_string();
        self.checklist.put(key, item.clone());
        self.push_record(RecordKind::Checklist(item));
        Ok(())
    }

    /// Record a decision-endpoint run.
    pub fn add_decision_run(
        &mut self,
        run: crate::review::decision::DecisionRun,
    ) -> Result<(), StoreError> {
        if self.decision_runs.contains_key(&run.id) {
            return Err(StoreError::Duplicate {
                kind: "decision run",
                id: run.id.clone(),
            });
        }
        self.decision_runs.put(run.id.clone(), run.clone());
        self.push_record(RecordKind::DecisionRun(run));
        Ok(())
    }

    /// Record a typed answer, with its raw answer JSON kept verbatim.
    pub fn add_typed_decision(
        &mut self,
        decision: crate::review::decision::TypedDecision,
    ) -> Result<(), StoreError> {
        let key = format!("{}:{}", decision.run, decision.question_id);
        if self.typed_decisions.contains_key(&key) {
            return Err(StoreError::Duplicate {
                kind: "typed decision",
                id: key,
            });
        }
        self.typed_decisions.put(key, decision.clone());
        self.push_record(RecordKind::TypedDecision(decision));
        Ok(())
    }

    /// Record an artifact, with its `.chain` digest as the integrity column.
    pub fn record_artifact(&mut self, artifact: ArtifactRef) {
        self.artifacts.put(artifact.name.clone(), artifact.clone());
    }

    /// Append a record to the stream and give it its position.
    fn push_record(&mut self, record: RecordKind) {
        self.next_seq += 1;
        self.log.push(ReviewRecord {
            seq: self.next_seq,
            record,
        });
    }

    /// Rebuild a store from its record stream.
    ///
    /// This is the property that makes the review a regenerable artifact: the stream is the
    /// review, and the projection is derived. A store replayed from its own records is equal to
    /// the store that produced them.
    #[must_use]
    pub fn replay(records: Vec<ReviewRecord>) -> Self {
        let mut store = ReviewStore::new();
        for record in records {
            store.next_seq = store.next_seq.max(record.seq);
            match &record.record {
                RecordKind::Protocol(protocol) => {
                    store
                        .protocols
                        .put(protocol_key(protocol), protocol.clone());
                    // The active protocol is the newest version of the newest id seen.
                    let current = store
                        .active_protocol
                        .as_ref()
                        .and_then(|id| {
                            store
                                .protocols
                                .iter()
                                .filter(|(_, p)| p.id == *id)
                                .map(|(_, p)| p.version)
                                .max()
                        })
                        .unwrap_or(0);
                    if protocol.version >= current {
                        store.active_protocol = Some(protocol.id.clone());
                    }
                }
                RecordKind::Report(report) => store.reports.put(report.id.clone(), report.clone()),
                RecordKind::Study(study) => store.studies.put(study.id.clone(), study.clone()),
                RecordKind::Decision(decision) => {
                    store
                        .decisions
                        .put(decision_key(decision), decision.clone());
                }
                RecordKind::Arbitration(resolution) => {
                    store
                        .arbitrations
                        .put(arbitration_key(resolution), resolution.clone());
                }
                RecordKind::Appraisal(assessment) => {
                    store.appraisals.put(
                        format!("{}::{}", assessment.study_id, assessment.outcome),
                        assessment.clone(),
                    );
                }
                RecordKind::Grade(grade) => store.grades.put(grade.outcome.clone(), grade.clone()),
                RecordKind::Reference(reference) => store
                    .references
                    .put(reference.key.clone(), reference.clone()),
                RecordKind::Checklist(item) => {
                    store.checklist.put(item.id.to_string(), item.clone())
                }
                RecordKind::DecisionRun(run) => {
                    store.decision_runs.put(run.id.clone(), run.clone())
                }
                RecordKind::TypedDecision(decision) => {
                    store.typed_decisions.put(
                        format!("{}:{}", decision.run, decision.question_id),
                        decision.clone(),
                    );
                }
            }
            store.log.push(record);
        }
        store
    }

    /// Whether an evidence pointer resolves inside this review.
    ///
    /// A pointer is `"<kind>:<id>"`. The kinds are the record kinds the store holds:
    /// `protocol`, `report`, `study`, `decision`, `arbitration`, `appraisal`, `grade`,
    /// `reference`, `checklist`, `artifact`. An unknown kind or an unknown id resolves to
    /// `false` — which is what makes the checklist gate a gate rather than a formality.
    #[must_use]
    pub fn resolves(&self, pointer: &str) -> bool {
        let Some((kind, id)) = pointer.split_once(':') else {
            return false;
        };
        match kind {
            "protocol" => self.protocols.iter().any(|(_, p)| p.id == id),
            "report" => self.reports.contains_key(&id.to_string()),
            "study" => self.studies.contains_key(&id.to_string()),
            "decision" => self.decisions.iter().any(|(_, d)| d.report_id == id),
            "arbitration" => self.arbitrations.iter().any(|(_, a)| a.report_id == id),
            "appraisal" => self.appraisals.iter().any(|(_, a)| a.study_id == id),
            "grade" => self.grades.contains_key(&id.to_string()),
            "reference" => self.references.contains_key(&id.to_string()),
            "checklist" => self.checklist.contains_key(&id.to_string()),
            "artifact" => self.artifacts.iter().any(|(_, a)| a.hash == id),
            "decision_run" => self.decision_runs.contains_key(&id.to_string()),
            "typed_decision" => self
                .typed_decisions
                .iter()
                .any(|(_, d)| d.question_id == id),
            _ => false,
        }
    }
}

/// The table key for a protocol version.
fn protocol_key(protocol: &Protocol) -> String {
    format!("{}@v{}", protocol.id, protocol.version)
}

/// The table key for a screening decision.
fn decision_key(decision: &ScreeningDecision) -> String {
    format!(
        "{}:{}:{}",
        decision.round, decision.reviewer, decision.report_id
    )
}

/// The table key for an arbiter resolution.
fn arbitration_key(resolution: &ArbiterResolution) -> String {
    format!("{}:{}", resolution.round, resolution.report_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::review::schema::{Criterion, Decision, ReportStatus, Source};

    fn protocol() -> Protocol {
        let mut protocol = Protocol::new("demo", "Does X improve Y?", "2024-06-30");
        protocol.inclusion = vec![Criterion {
            id: "i1".into(),
            text: "RCTs".into(),
        }];
        protocol
    }

    fn report(id: &str) -> Report {
        Report {
            id: id.into(),
            source: Source::Database,
            title: format!("report {id}"),
            doi: Some(format!("10.1000/{id}")),
            status: ReportStatus::Identified,
            at_ms: 1,
        }
    }

    #[test]
    fn a_screening_decision_before_the_lock_is_refused() {
        let mut store = ReviewStore::new();
        store.register_protocol(protocol()).unwrap();
        let decision = ScreeningDecision {
            report_id: "r1".into(),
            reviewer: "reviewer-a".into(),
            round: 1,
            blinded: true,
            decision: Decision::Include,
            reason: None,
            at_ms: 2,
        };
        assert!(matches!(
            store.record_decision(decision),
            Err(StoreError::Protocol(
                ProtocolError::ScreeningBeforeLock { .. }
            ))
        ));
        store.lock(10).unwrap();
        assert!(store
            .record_decision(ScreeningDecision {
                report_id: "r1".into(),
                reviewer: "reviewer-a".into(),
                round: 1,
                blinded: true,
                decision: Decision::Include,
                reason: None,
                at_ms: 2,
            })
            .is_ok());
    }

    #[test]
    fn the_projection_is_rebuilt_exactly_from_the_record_stream() {
        let mut store = ReviewStore::new();
        store.register_protocol(protocol()).unwrap();
        store.lock(10).unwrap();
        store.add_report(report("r1")).unwrap();
        store.add_report(report("r2")).unwrap();
        store
            .add_study(Study {
                id: "s1".into(),
                title: "study one".into(),
                report_ids: vec!["r1".into()],
                included: true,
                exclusion: None,
            })
            .unwrap();

        let replayed = ReviewStore::replay(store.records().to_vec());
        assert_eq!(replayed.records().len(), store.records().len());
        assert_eq!(replayed.reports.len(), store.reports.len());
        assert_eq!(replayed.studies.len(), store.studies.len());
        assert_eq!(
            replayed.active_protocol().map(|p| p.hash.clone()),
            store.active_protocol().map(|p| p.hash.clone())
        );
        assert_eq!(replayed.records(), store.records());
    }

    #[test]
    fn a_later_protocol_version_becomes_the_active_one_and_the_old_one_stays() {
        let mut store = ReviewStore::new();
        store.register_protocol(protocol()).unwrap();
        store.lock(10).unwrap();
        let v1 = store.active_protocol().cloned().unwrap();

        let mut next = store.next_protocol_version().unwrap();
        next.question = "Does X improve Z?".into();
        store.register_protocol(next).unwrap();
        store.lock(20).unwrap();

        let active = store.active_protocol().unwrap();
        assert_eq!(active.version, 2);
        assert_eq!(store.protocols.iter().count(), 2, "both versions are kept");
        let v1_stored = store
            .protocols
            .iter()
            .find(|(_, p)| p.version == 1)
            .map(|(_, p)| p.clone())
            .unwrap();
        assert_eq!(v1_stored.hash, v1.hash, "the locked v1 is untouched");
    }

    #[test]
    fn evidence_pointers_resolve_only_against_records_that_exist() {
        let mut store = ReviewStore::new();
        store.register_protocol(protocol()).unwrap();
        store.lock(10).unwrap();
        store.add_report(report("r1")).unwrap();
        assert!(store.resolves("report:r1"));
        assert!(!store.resolves("report:r2"));
        assert!(store.resolves("protocol:demo"));
        assert!(!store.resolves("protocol:other"));
        assert!(!store.resolves("nonsense"));
        assert!(!store.resolves("report:r1:extra"));
    }
}

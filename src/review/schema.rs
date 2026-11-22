//! The review record schema — the faces a PRISMA 2020 review is made of.
//!
//! A review is a **record stream**, not a document. Every fact the report will later assert —
//! which report was identified, who screened it, what the two screeners disagreed about, how
//! risky the included study is, whether a reference is real — is a record here, and the report is
//! a *projection* of these records. That is the whole point: a PRISMA flow whose numbers are
//! typed in by hand is a drawing, and a drawing cannot be checked.
//!
//! ## The five record kinds and the three flow stages
//!
//! | record | what it is | where it lives in the flow |
//! |---|---|---|
//! | [`Protocol`] | the pre-registration: question, searches, criteria, analysis plan | before anything else exists |
//! | [`Report`] | a document found by a search | identified → screened → assessed → included/excluded |
//! | [`Study`] | the unit of analysis a report describes | included/excluded |
//! | [`ScreeningDecision`] | one reviewer's call on one report, in one round | the screening audit |
//! | [`ArbiterResolution`] | the third reviewer's call when the first two disagreed | the screening audit |
//! | [`RoB2`] / [`Grade`] | risk of bias per study, certainty per outcome | the appraisal |
//! | [`Reference`] | a citation the manuscript makes | the citation gate |
//! | [`ChecklistItem`] | one of the 27 PRISMA 2020 items and the evidence behind it | the render gate |
//!
//! ## Why reports and studies are different records
//!
//! PRISMA 2020 counts **reports** (documents) and **studies** (the things analysed) separately,
//! because one report can describe several studies and one study can be described by several
//! reports. Collapsing them into one "paper" record is the most common way a published flow
//! stops being checkable, so this schema keeps them apart and the flow generator counts each on
//! its own terms.

use serde::{Deserialize, Serialize};

/// The stage of the PRISMA 2020 flow a decision was taken at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Before screening: duplicate records, records removed by automation.
    Identification,
    /// Title/abstract screening.
    Screening,
    /// Full-text eligibility assessment.
    Eligibility,
}

impl Stage {
    /// The stage's name, as PRISMA 2020 labels it in the flow diagram.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Stage::Identification => "identification",
            Stage::Screening => "screening",
            Stage::Eligibility => "eligibility",
        }
    }
}

/// Why a report left the flow.
///
/// The named reasons are the ones PRISMA 2020's template asks for; [`ExclusionReason::Other`]
/// carries a free-text reason so a review is never forced to mislabel an exclusion to fit the
/// enum. An exclusion with no reason is not representable — the type has no `None` variant.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionReason {
    /// The same work found twice.
    Duplicate,
    /// Removed before screening by an automation tool (the PRISMA 2020 "records removed by
    /// automation tools" box).
    AutomationRemoved,
    /// Sought for retrieval but the full text could not be obtained.
    NotRetrieved,
    /// The population is not the one the protocol asked for.
    WrongPopulation,
    /// The intervention is not the one the protocol asked for.
    WrongIntervention,
    /// The comparator is not the one the protocol asked for.
    WrongComparator,
    /// The outcome is not the one the protocol asked for.
    WrongOutcome,
    /// The study design is not the one the protocol asked for.
    WrongDesign,
    /// The study is too short to answer the protocol's question.
    InadequateDuration,
    /// The study reports nothing usable for the synthesis.
    NoUsableData,
    /// Anything else — the reason is spelled out.
    Other(String),
}

impl ExclusionReason {
    /// The reason's stable key, used in the flow report and in the exclusion tables.
    #[must_use]
    pub fn key(&self) -> String {
        match self {
            ExclusionReason::Duplicate => "duplicate".into(),
            ExclusionReason::AutomationRemoved => "automation_removed".into(),
            ExclusionReason::NotRetrieved => "not_retrieved".into(),
            ExclusionReason::WrongPopulation => "wrong_population".into(),
            ExclusionReason::WrongIntervention => "wrong_intervention".into(),
            ExclusionReason::WrongComparator => "wrong_comparator".into(),
            ExclusionReason::WrongOutcome => "wrong_outcome".into(),
            ExclusionReason::WrongDesign => "wrong_design".into(),
            ExclusionReason::InadequateDuration => "inadequate_duration".into(),
            ExclusionReason::NoUsableData => "no_usable_data".into(),
            ExclusionReason::Other(text) => format!("other:{text}"),
        }
    }
}

/// Where a report was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A bibliographic database (the PRISMA 2020 "databases" row).
    Database,
    /// A trial/registration register.
    Register,
    /// A website (including citation chasing of included studies' references).
    Website,
    /// A citation of an already-included study.
    Citation,
    /// Any other source.
    Other,
}

impl Source {
    /// The source's stable key, used in the flow report.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Source::Database => "database",
            Source::Register => "register",
            Source::Website => "website",
            Source::Citation => "citation",
            Source::Other => "other",
        }
    }
}

/// A report's state in the flow.
///
/// The non-terminal states ([`ReportStatus::Identified`], [`ReportStatus::Screened`],
/// [`ReportStatus::Assessed`]) are the ones that make a flow *unfinished*. The flow generator
/// counts them as pending and the render gate refuses to render a report with pending records —
/// a flow with a hole in it is not a flow.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ReportStatus {
    /// Found by a search; not yet screened.
    Identified,
    /// Screened; the outcome has not been recorded yet.
    Screened,
    /// Full text sought but not obtained.
    NotRetrieved,
    /// Full text assessed for eligibility; the outcome has not been recorded yet.
    Assessed,
    /// Left the flow, with the stage it left at and the reason.
    Excluded {
        /// Where it left.
        at: Stage,
        /// Why it left.
        reason: ExclusionReason,
    },
    /// A report of an included study.
    Included,
}

impl ReportStatus {
    /// The stage this report has reached.
    #[must_use]
    pub fn stage(&self) -> Stage {
        match self {
            ReportStatus::Identified => Stage::Identification,
            ReportStatus::Screened => Stage::Screening,
            ReportStatus::NotRetrieved | ReportStatus::Assessed | ReportStatus::Included => {
                Stage::Eligibility
            }
            ReportStatus::Excluded { at, .. } => *at,
        }
    }

    /// Whether the report has reached a terminal state.
    #[must_use]
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            ReportStatus::NotRetrieved | ReportStatus::Excluded { .. } | ReportStatus::Included
        )
    }
}

/// A document found by a search — the unit the flow counts at screening and eligibility.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    /// Stable identifier, unique within the review.
    pub id: String,
    /// Where it was found.
    pub source: Source,
    /// Its title, as recorded at identification.
    pub title: String,
    /// Its DOI, when the source carried one.
    pub doi: Option<String>,
    /// Where it is in the flow.
    pub status: ReportStatus,
    /// When the record was written, epoch milliseconds.
    pub at_ms: u64,
}

/// The unit of analysis: what the review actually includes.
///
/// A study may be described by several reports ([`Study::report_ids`]) and a report may describe
/// several studies; the flow counts both sides separately, as PRISMA 2020 requires.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Study {
    /// Stable identifier, unique within the review.
    pub id: String,
    /// Its title.
    pub title: String,
    /// The reports that describe it.
    pub report_ids: Vec<String>,
    /// Whether it is included in the synthesis.
    pub included: bool,
    /// Why it was excluded, when it was.
    pub exclusion: Option<ExclusionReason>,
}

/// A reviewer's call on one report in one round.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// Keep it.
    Include,
    /// Drop it.
    Exclude,
}

impl Decision {
    /// Whether two decisions agree.
    #[must_use]
    pub fn agrees_with(self, other: Decision) -> bool {
        matches!(
            (self, other),
            (Decision::Include, Decision::Include) | (Decision::Exclude, Decision::Exclude)
        )
    }
}

/// One reviewer's screening decision on one report.
///
/// `blinded` records that the decision was taken without seeing the other reviewer's decision.
/// The screening audit counts only blinded decisions: an unblinded second opinion is not
/// independent, and pretending it is would inflate the agreement statistic the audit exists to
/// measure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreeningDecision {
    /// The report screened.
    pub report_id: String,
    /// The reviewer's identifier.
    pub reviewer: String,
    /// The screening round (round 1 = title/abstract, round 2 = full text, …).
    pub round: u32,
    /// Whether the decision was taken blind to the other reviewer's decision.
    pub blinded: bool,
    /// The decision itself.
    pub decision: Decision,
    /// The exclusion reason, when the decision was to exclude.
    pub reason: Option<ExclusionReason>,
    /// When the decision was taken, epoch milliseconds.
    pub at_ms: u64,
}

/// The third reviewer's call on a report the first two disagreed about.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArbiterResolution {
    /// The report arbitrated.
    pub report_id: String,
    /// The screening round.
    pub round: u32,
    /// The arbiter's identifier.
    pub arbiter: String,
    /// The decision that stands.
    pub decision: Decision,
    /// When it was taken, epoch milliseconds.
    pub at_ms: u64,
}

/// One RoB 2 domain's judgement for one study and one outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rob2Domain {
    /// The domain's identifier (`D1` … `D5`).
    pub id: String,
    /// The domain's judgement.
    pub judgement: Rob2Judgement,
    /// Why — the supporting note a reader can check.
    pub note: String,
}

/// A RoB 2 judgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rob2Judgement {
    /// Low risk.
    Low,
    /// Some concerns.
    SomeConcerns,
    /// High risk.
    High,
}

impl Rob2Judgement {
    /// The judgement's stable key, used in the report.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Rob2Judgement::Low => "low",
            Rob2Judgement::SomeConcerns => "some_concerns",
            Rob2Judgement::High => "high",
        }
    }
}

/// RoB 2 risk of bias for one included study, for one outcome.
///
/// The overall judgement is **derived** from the domain judgements by
/// [`Rob2Assessment::overall`]; it is never typed in by hand, because a hand-written overall
/// judgement can disagree with its own domains and nothing would notice.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rob2Assessment {
    /// The study assessed.
    pub study_id: String,
    /// The result the assessment is about.
    pub outcome: String,
    /// The domain judgements.
    pub domains: Vec<Rob2Domain>,
}

/// The five RoB 2 domains, in order.
pub const ROB2_DOMAINS: [&str; 5] = ["D1", "D2", "D3", "D4", "D5"];

impl Rob2Assessment {
    /// The overall risk-of-bias judgement derived from the domain judgements.
    ///
    /// One `High` domain makes the study `High`; otherwise one `SomeConcerns` domain makes it
    /// `SomeConcerns`; otherwise `Low`. This is the aggregation the Cochrane RoB 2 tables use,
    /// stated as a rule rather than as the full signalling-question tree: the signalling
    /// questions themselves are answered by the reviewer and land in [`Rob2Domain::judgement`],
    /// and this function is the mechanical step that turns them into the one number GRADE
    /// consumes. It is deliberately *not* a re-implementation of the RoB 2 algorithm — the
    /// algorithm is a decision tree over signalling questions and belongs in the reviewer's
    /// hands, with the domains as its evidence.
    #[must_use]
    pub fn overall(&self) -> Rob2Judgement {
        if self
            .domains
            .iter()
            .any(|d| d.judgement == Rob2Judgement::High)
        {
            Rob2Judgement::High
        } else if self
            .domains
            .iter()
            .any(|d| d.judgement == Rob2Judgement::SomeConcerns)
        {
            Rob2Judgement::SomeConcerns
        } else {
            Rob2Judgement::Low
        }
    }

    /// The domain with the given id, if the assessment has one.
    #[must_use]
    pub fn domain(&self, id: &str) -> Option<&Rob2Domain> {
        self.domains.iter().find(|d| d.id == id)
    }
}

/// A GRADE certainty rating for one outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Grade {
    /// The outcome the certainty is about.
    pub outcome: String,
    /// The certainty rating.
    pub certainty: Certainty,
    /// Why the certainty was lowered.
    pub downgrades: Vec<DowngradeReason>,
    /// Why the certainty was raised.
    pub upgrades: Vec<UpgradeReason>,
}

/// A GRADE downgrade reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DowngradeReason {
    /// Risk of bias in the included studies.
    RiskOfBias,
    /// The studies disagree.
    Inconsistency,
    /// The evidence does not answer the protocol's question directly.
    Indirectness,
    /// The estimate is imprecise.
    Imprecision,
    /// Selective reporting.
    PublicationBias,
}

impl DowngradeReason {
    /// The reason's stable key, used in the report.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            DowngradeReason::RiskOfBias => "risk of bias",
            DowngradeReason::Inconsistency => "inconsistency",
            DowngradeReason::Indirectness => "indirectness",
            DowngradeReason::Imprecision => "imprecision",
            DowngradeReason::PublicationBias => "publication bias",
        }
    }
}

/// A GRADE upgrade reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeReason {
    /// A large magnitude of effect.
    LargeEffect,
    /// A dose-response gradient.
    DoseResponse,
    /// Residual confounding would reduce the observed effect.
    OpposingBias,
}

impl UpgradeReason {
    /// The reason's stable key, used in the report.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            UpgradeReason::LargeEffect => "large effect",
            UpgradeReason::DoseResponse => "dose-response gradient",
            UpgradeReason::OpposingBias => "opposing bias",
        }
    }
}

/// A GRADE certainty rating.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Certainty {
    /// High.
    High,
    /// Moderate.
    Moderate,
    /// Low.
    Low,
    /// Very low.
    VeryLow,
}

impl Certainty {
    /// The certainty's stable key, used in the report.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Certainty::High => "high",
            Certainty::Moderate => "moderate",
            Certainty::Low => "low",
            Certainty::VeryLow => "very_low",
        }
    }

    /// Lower the certainty by `levels`, stopping at [`Certainty::VeryLow`].
    #[must_use]
    pub fn downgrade(self, levels: u8) -> Certainty {
        match (self, levels) {
            (Certainty::High, 0) => Certainty::High,
            (Certainty::High, 1) => Certainty::Moderate,
            (Certainty::High, _) => Certainty::Low,
            (Certainty::Moderate, 0) => Certainty::Moderate,
            (Certainty::Moderate, 1) => Certainty::Low,
            (Certainty::Moderate, _) => Certainty::VeryLow,
            (Certainty::Low, 0) => Certainty::Low,
            (Certainty::Low, _) => Certainty::VeryLow,
            (Certainty::VeryLow, _) => Certainty::VeryLow,
        }
    }

    /// Raise the certainty by `levels`, stopping at [`Certainty::High`].
    #[must_use]
    pub fn upgrade(self, levels: u8) -> Certainty {
        match (self, levels) {
            (Certainty::VeryLow, 0) => Certainty::VeryLow,
            (Certainty::VeryLow, 1) => Certainty::Low,
            (Certainty::VeryLow, 2) => Certainty::Moderate,
            (Certainty::VeryLow, _) => Certainty::High,
            (Certainty::Low, 0) => Certainty::Low,
            (Certainty::Low, 1) => Certainty::Moderate,
            (Certainty::Low, _) => Certainty::High,
            (Certainty::Moderate, 0) => Certainty::Moderate,
            (Certainty::Moderate, _) => Certainty::High,
            (Certainty::High, _) => Certainty::High,
        }
    }
}

/// A citation the manuscript makes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reference {
    /// The citation key used in the manuscript.
    pub key: String,
    /// The DOI, lowercased and without a resolver prefix.
    pub doi: String,
    /// The title as the manuscript gives it.
    pub title: String,
    /// The publication year.
    pub year: u32,
    /// Evidence pointers — what in the review backs this citation.
    pub evidence: Vec<String>,
}

/// One of the 27 PRISMA 2020 checklist items, with the evidence behind it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChecklistItem {
    /// The item number, 1..=27.
    pub id: u8,
    /// The item's sub-item labels (`"1a"`, `"1b"`, …).
    pub subitems: Vec<String>,
    /// The item's title.
    pub title: String,
    /// Evidence pointers — **at least one is required** for the report to render.
    pub evidence: Vec<String>,
}

/// One entry of the PRISMA 2020 checklist template.
#[derive(Clone, Copy, Debug)]
pub struct ChecklistTemplate {
    /// The item number.
    pub id: u8,
    /// The item's sub-item labels.
    pub subitems: &'static [&'static str],
    /// The item's title.
    pub title: &'static str,
}

/// The PRISMA 2020 checklist: 27 items, each with its sub-items.
///
/// The item numbers and sub-item letters are PRISMA 2020's own; the titles are the item names
/// the checklist uses. This table is the *gate*: a report may not render unless every item here
/// carries an evidence pointer that resolves inside the review.
pub const PRISMA_2020: [ChecklistTemplate; 27] = [
    ChecklistTemplate {
        id: 1,
        subitems: &["1a", "1b"],
        title: "Title — identify the report as a systematic review",
    },
    ChecklistTemplate {
        id: 2,
        subitems: &["2a", "2b", "2c", "2d", "2e", "2f", "2g", "2h", "2i"],
        title: "Abstract — structured summary",
    },
    ChecklistTemplate {
        id: 3,
        subitems: &["3a", "3b"],
        title: "Introduction — rationale and objectives",
    },
    ChecklistTemplate {
        id: 4,
        subitems: &["4a", "4b", "4c", "4d", "4e", "4f"],
        title: "Methods — eligibility criteria",
    },
    ChecklistTemplate {
        id: 5,
        subitems: &["5a", "5b", "5c", "5d", "5e"],
        title: "Methods — information sources",
    },
    ChecklistTemplate {
        id: 6,
        subitems: &["6a", "6b"],
        title: "Methods — search strategy",
    },
    ChecklistTemplate {
        id: 7,
        subitems: &["7a", "7b"],
        title: "Methods — selection process",
    },
    ChecklistTemplate {
        id: 8,
        subitems: &["8a", "8b", "8c", "8d"],
        title: "Methods — data collection process",
    },
    ChecklistTemplate {
        id: 9,
        subitems: &["9a", "9b"],
        title: "Methods — data items",
    },
    ChecklistTemplate {
        id: 10,
        subitems: &["10a", "10b", "10c"],
        title: "Methods — risk of bias assessment",
    },
    ChecklistTemplate {
        id: 11,
        subitems: &["11a", "11b", "11c", "11d", "11e", "11f"],
        title: "Methods — synthesis methods",
    },
    ChecklistTemplate {
        id: 12,
        subitems: &["12a"],
        title: "Methods — reporting bias assessment",
    },
    ChecklistTemplate {
        id: 13,
        subitems: &["13a"],
        title: "Methods — certainty assessment",
    },
    ChecklistTemplate {
        id: 14,
        subitems: &["14a"],
        title: "Methods — other methods",
    },
    ChecklistTemplate {
        id: 15,
        subitems: &["15a", "15b", "15c", "15d"],
        title: "Results — study selection",
    },
    ChecklistTemplate {
        id: 16,
        subitems: &["16a", "16b", "16c"],
        title: "Results — study characteristics",
    },
    ChecklistTemplate {
        id: 17,
        subitems: &["17a", "17b"],
        title: "Results — risk of bias in studies",
    },
    ChecklistTemplate {
        id: 18,
        subitems: &["18a", "18b"],
        title: "Results — results of individual studies",
    },
    ChecklistTemplate {
        id: 19,
        subitems: &["19a", "19b", "19c", "19d"],
        title: "Results — results of syntheses",
    },
    ChecklistTemplate {
        id: 20,
        subitems: &["20a"],
        title: "Results — reporting bias",
    },
    ChecklistTemplate {
        id: 21,
        subitems: &["21a", "21b", "21c"],
        title: "Results — certainty of evidence",
    },
    ChecklistTemplate {
        id: 22,
        subitems: &["22a", "22b", "22c"],
        title: "Discussion — interpretation",
    },
    ChecklistTemplate {
        id: 23,
        subitems: &["23a", "23b", "23c"],
        title: "Discussion — limitations of the evidence and the process",
    },
    ChecklistTemplate {
        id: 24,
        subitems: &["24a"],
        title: "Discussion — implications for future research",
    },
    ChecklistTemplate {
        id: 25,
        subitems: &["25a", "25b", "25c"],
        title: "Other information — registration and protocol",
    },
    ChecklistTemplate {
        id: 26,
        subitems: &["26a", "26b"],
        title: "Other information — support",
    },
    ChecklistTemplate {
        id: 27,
        subitems: &["27a"],
        title: "Other information — competing interests",
    },
];

/// The 27 PRISMA 2020 sub-items in total — the number the checklist is known by.
pub const PRISMA_2020_ITEM_COUNT: usize = 27;

/// An inclusion or exclusion criterion, as written in the protocol.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Criterion {
    /// A short stable key.
    pub id: String,
    /// The criterion's text.
    pub text: String,
}

/// The pre-registration: the protocol, hashed and locked before any screening record exists.
///
/// A change to a locked protocol is **a new version**, never an edit — see
/// [`crate::review::protocol`]. The `hash` field is the digest of the canonical bytes of every
/// other field; [`crate::review::protocol::verify_protocol`] recomputes it and refuses a
/// protocol whose content has drifted from its hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Protocol {
    /// The protocol's stable identifier — every version shares it.
    pub id: String,
    /// The version number, 1-based. A change after lock increments it.
    pub version: u32,
    /// The review question.
    pub question: String,
    /// The search strings, one per source.
    pub search_strings: Vec<String>,
    /// The inclusion criteria.
    pub inclusion: Vec<Criterion>,
    /// The exclusion criteria.
    pub exclusion: Vec<Criterion>,
    /// The analysis plan.
    pub analysis_plan: String,
    /// The date the literature search covers up to, `YYYY-MM-DD`. A citation published after
    /// this date is *post-cutoff* and the citation gate rejects it.
    pub search_cutoff: String,
    /// Whether the protocol is locked.
    pub locked: bool,
    /// The digest of the canonical bytes — empty until the protocol is locked.
    pub hash: String,
    /// When the protocol was locked, epoch milliseconds.
    pub locked_at_ms: u64,
}

impl Protocol {
    /// A new, unlocked version 1 of a protocol.
    #[must_use]
    pub fn new(
        id: impl Into<String>,
        question: impl Into<String>,
        search_cutoff: impl Into<String>,
    ) -> Self {
        Protocol {
            id: id.into(),
            version: 1,
            question: question.into(),
            search_strings: Vec::new(),
            inclusion: Vec::new(),
            exclusion: Vec::new(),
            analysis_plan: String::new(),
            search_cutoff: search_cutoff.into(),
            locked: false,
            hash: String::new(),
            locked_at_ms: 0,
        }
    }

    /// The cutoff year, parsed from [`Protocol::search_cutoff`].
    ///
    /// `None` when the cutoff is absent or unparseable — and the citation gate treats an
    /// unparseable cutoff as a **refusal**, not as "no cutoff": a gate with no cutoff would let
    /// every post-cutoff citation through, which is the failure mode the gate exists to stop.
    #[must_use]
    pub fn cutoff_year(&self) -> Option<u32> {
        self.search_cutoff.get(..4)?.parse::<u32>().ok()
    }
}

/// One record in the review's append-only stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewRecord {
    /// The record's position in the stream, from 1. Never reused, never skipped.
    pub seq: u64,
    /// What the record is.
    #[serde(flatten)]
    pub record: RecordKind,
}

/// The kinds of record the review stream carries.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RecordKind {
    /// A protocol version.
    Protocol(Protocol),
    /// A report.
    Report(Report),
    /// A study.
    Study(Study),
    /// A screening decision.
    Decision(ScreeningDecision),
    /// An arbiter resolution.
    Arbitration(ArbiterResolution),
    /// A risk-of-bias assessment.
    Appraisal(Rob2Assessment),
    /// A certainty rating.
    Grade(Grade),
    /// A reference.
    Reference(Reference),
    /// A checklist item.
    Checklist(ChecklistItem),
    /// A run of a decision endpoint.
    DecisionRun(crate::review::decision::DecisionRun),
    /// One typed answer from a decision endpoint.
    TypedDecision(crate::review::decision::TypedDecision),
}

impl RecordKind {
    /// The record's kind key, as it appears in the stream.
    #[must_use]
    pub fn key(&self) -> &'static str {
        match self {
            RecordKind::Protocol(_) => "protocol",
            RecordKind::Report(_) => "report",
            RecordKind::Study(_) => "study",
            RecordKind::Decision(_) => "decision",
            RecordKind::Arbitration(_) => "arbitration",
            RecordKind::Appraisal(_) => "appraisal",
            RecordKind::Grade(_) => "grade",
            RecordKind::Reference(_) => "reference",
            RecordKind::Checklist(_) => "checklist",
            RecordKind::DecisionRun(_) => "decision_run",
            RecordKind::TypedDecision(_) => "typed_decision",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_checklist_has_twenty_seven_items_numbered_in_order() {
        assert_eq!(PRISMA_2020.len(), PRISMA_2020_ITEM_COUNT);
        for (i, item) in PRISMA_2020.iter().enumerate() {
            assert_eq!(item.id as usize, i + 1, "item {} is out of order", item.id);
            assert!(
                !item.subitems.is_empty(),
                "item {} has no sub-items",
                item.id
            );
            assert!(!item.title.is_empty(), "item {} has no title", item.id);
        }
    }

    #[test]
    fn a_report_status_reports_its_stage_and_whether_it_is_terminal() {
        assert_eq!(ReportStatus::Identified.stage(), Stage::Identification);
        assert_eq!(ReportStatus::Screened.stage(), Stage::Screening);
        assert_eq!(ReportStatus::Assessed.stage(), Stage::Eligibility);
        assert!(!ReportStatus::Screened.is_terminal());
        assert!(ReportStatus::Included.is_terminal());
        assert!(ReportStatus::NotRetrieved.is_terminal());
        assert!(ReportStatus::Excluded {
            at: Stage::Screening,
            reason: ExclusionReason::WrongDesign
        }
        .is_terminal());
    }

    #[test]
    fn certainty_downgrades_and_upgrades_stop_at_the_ends() {
        assert_eq!(Certainty::High.downgrade(1), Certainty::Moderate);
        assert_eq!(Certainty::High.downgrade(2), Certainty::Low);
        assert_eq!(Certainty::High.downgrade(9), Certainty::Low);
        assert_eq!(Certainty::VeryLow.downgrade(1), Certainty::VeryLow);
        assert_eq!(Certainty::VeryLow.upgrade(3), Certainty::High);
        assert_eq!(Certainty::High.upgrade(1), Certainty::High);
    }

    #[test]
    fn a_high_domain_makes_the_overall_judgement_high() {
        let assessment = Rob2Assessment {
            study_id: "s1".into(),
            outcome: "mortality".into(),
            domains: vec![
                Rob2Domain {
                    id: "D1".into(),
                    judgement: Rob2Judgement::Low,
                    note: String::new(),
                },
                Rob2Domain {
                    id: "D3".into(),
                    judgement: Rob2Judgement::High,
                    note: String::new(),
                },
            ],
        };
        assert_eq!(assessment.overall(), Rob2Judgement::High);
    }

    #[test]
    fn the_cutoff_year_is_read_from_the_protocol_and_absent_when_unparseable() {
        let mut protocol = Protocol::new("p1", "q", "2024-06-30");
        assert_eq!(protocol.cutoff_year(), Some(2024));
        protocol.search_cutoff = "not-a-date".into();
        assert_eq!(protocol.cutoff_year(), None);
    }
}

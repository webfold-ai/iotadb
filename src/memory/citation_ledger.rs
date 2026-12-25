//! `citation_ledger` — the record of every passage read, not only the ones cited.
//!
//! lq-ai's citation ledger (ADR 0018) and its fiduciary-grade gate (D3) are the idea; this is
//! the idea built here, at our layer, on the verifier we already have. Three shapes:
//!
//! - [`LedgerEntry`]: one per (turn, source brought into context). It references a passage by
//!   `source_id`, byte range and the digest of the quote — never the quote itself (ADR 0018 D5,
//!   the no-raw-payload guarantee: the ledger is an index, the content stays in the document).
//! - [`Verdict`]: what the verification cascade said about a cited passage. `Exact` and
//!   `Tolerant` are PASS (the quote is present, verbatim within the fold); `Supported` is a
//!   judge's yes, labelled supported and never shown as verbatim; `Unverified` and `Failed` are
//!   FAIL, surfaced and never silently emitted; `Provenance` is a passage read and asserted by
//!   nobody — not an assertion, excluded from the gate.
//! - [`GateVerdict`]: derived, never asserted. [`CitationLedger::gate`] counts a turn's entries
//!   into pass / supported / fail and names the turn `FiduciaryGrade`, `SupportedOnly` or
//!   `Flagged`. A citation whose passage was never read in this matter is `Failed(NeverRead)`:
//!   the agent cannot cite what it did not read.
//!
//! # Where it lives
//!
//! The ledger is a record type of the one journal ([`crate::memory::journal`]): a `Read` and a
//! `Cite` are [`JournalEvent::Ledger`] lines, appended under the flock and fsynced like every
//! other line, and the ledger is rebuilt from the journal by [`CitationLedger::open`], the way
//! [`crate::memory::claim_book::ClaimBook`] is. An [`EphemeralJournal`] is the RAM-only control
//! (`is_durable() == false`): its ledger is gone when the process exits, which is exactly what
//! the restart test proves against it.
//!
//! # The cascade seam
//!
//! [`Cascade`] is the verification the ledger runs on a citation. [`ExactOnly`] is shipped: the
//! exact, byte-for-byte stage of [`crate::memory::citation::verify`]. The tolerant stage (the
//! normalization fold and the 95 percent ratio) is a wirefold string primitive still to land;
//! until it does, a quote that differs by a smart quote is `Unverified` here, and the
//! `ExactThenTolerant` impl slots in behind the same seam without touching the ledger. The
//! paraphrase judge and the ensemble are further impls of the same trait.
//!
//! JSON in and out goes through `wirefold::codec::syntax` — never `serde_json`.
//!
//! # Mutation controls (`IOTADB_MUTANT=<name>`, `mutants` feature)
//!
//! - `ledger-skip-uncited`: reads are recorded only when cited, so a passage read and never
//!   cited is missing — `every_passage_read_is_recorded_not_only_cited` goes red.
//! - `gate-ignore-failed`: the gate skips failed entries —
//!   `a_citation_whose_passage_was_never_read_fails_the_gate` goes red.

use crate::memory::citation::{Citation, CitationError};
use crate::memory::journal::{Journal, JournalEvent, KvlogJournal, KVLOG_COLL};
use crate::memory::json_compat::{jnum, jstr, TermExt};
use wirefold::codec::syntax::{render_surface, Atom, Surface, SyntaxTerm};

/// What kind of source a passage was read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    /// A whole document in the store.
    Document,
    /// A chunk of a document.
    Chunk,
    /// A source fetched from outside (a statute, a case, a web page) and materialised.
    External,
    /// The output of a tool, read for provenance only.
    Tool,
}

impl SourceKind {
    /// The wire name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Document => "document",
            Self::Chunk => "chunk",
            Self::External => "external",
            Self::Tool => "tool",
        }
    }

    fn from_name(s: &str) -> Option<Self> {
        Some(match s {
            "document" => Self::Document,
            "chunk" => Self::Chunk,
            "external" => Self::External,
            "tool" => Self::Tool,
            _ => return None,
        })
    }
}

/// How a supported (non-verbatim) verdict was reached.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    /// One judge model answered yes or partial.
    ParaphraseJudge,
    /// Several judges, all agreeing.
    EnsembleStrict,
    /// Several judges, a majority agreeing.
    EnsembleMajority,
}

impl Method {
    /// The wire name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::ParaphraseJudge => "paraphrase_judge",
            Self::EnsembleStrict => "ensemble_strict",
            Self::EnsembleMajority => "ensemble_majority",
        }
    }

    fn from_name(s: &str) -> Option<Self> {
        Some(match s {
            "paraphrase_judge" => Self::ParaphraseJudge,
            "ensemble_strict" => Self::EnsembleStrict,
            "ensemble_majority" => Self::EnsembleMajority,
            _ => return None,
        })
    }
}

/// Why a citation failed rather than merely went unverified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FailReason {
    /// The cited passage was never read in this matter: the assertion is not derived from
    /// anything the agent brought into context.
    NeverRead,
    /// Verification could not run on the citation as stated (empty quote, range out of bounds,
    /// range off a character boundary, a citation inconsistent with itself).
    Verify(String),
}

/// A cascade's confidence, in basis points so a ledger line compares and replays exactly:
/// 10000 is 1.0. The tolerant stage's confidence is its ratio over 100; a judge's is the
/// confidence it reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Confidence(u32);

impl Confidence {
    /// The full-confidence value.
    pub const FULL: Self = Self(10_000);
    /// The least confidence the tolerant stage records (its ratio floor, 95, over 100).
    pub const TOLERANT_FLOOR: Self = Self(9_500);

    /// From a value in `0.0..=1.0`; anything outside is clamped.
    #[must_use]
    pub fn from_value(value: f64) -> Self {
        Self((value.clamp(0.0, 1.0) * 10_000.0).round() as u32)
    }

    /// From a ratio in `0.0..=100.0` (the tolerant stage's scale).
    #[must_use]
    pub fn from_ratio(ratio: f64) -> Self {
        Self((ratio.clamp(0.0, 100.0) * 100.0).round() as u32)
    }

    /// The confidence as a value in `0.0..=1.0`.
    #[must_use]
    pub fn value(&self) -> f64 {
        f64::from(self.0) / 10_000.0
    }
}

impl std::fmt::Display for Confidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:.4}", self.value())
    }
}

/// What the cascade said about one cited passage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The quote is at the offsets byte for byte. PASS.
    Exact,
    /// The quote is at the offsets after the normalization fold (ratio at or above 95); the
    /// confidence is the ratio over 100. PASS.
    Tolerant(Confidence),
    /// A judge supports the claim but the quote is not verbatim. SUPPORTED, with a confidence.
    Supported(Method, Confidence),
    /// The text at the offsets is not the quote. FAIL, shown as unverified.
    Unverified,
    /// Verification could not run, or the passage was never read. FAIL.
    Failed(FailReason),
    /// Read, asserted by nobody. Not an assertion; the gate does not count it.
    Provenance,
}

impl Verdict {
    /// The confidence the cascade recorded, when it recorded one.
    #[must_use]
    pub fn confidence(&self) -> Option<f64> {
        match self {
            Self::Exact => Some(1.0),
            Self::Tolerant(c) | Self::Supported(_, c) => Some(c.value()),
            Self::Unverified | Self::Failed(_) | Self::Provenance => None,
        }
    }

    /// The wire name of the status, as the gate's PASS / SUPPORTED / FAIL sets spell them.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Exact => "exact_match",
            Self::Tolerant(_) => "tolerant_match",
            Self::Supported(m, _) => m.name(),
            Self::Unverified => "unverified",
            Self::Failed(_) => "failed",
            Self::Provenance => "provenance",
        }
    }

    /// Which gate bucket an entry with this verdict counts in.
    #[must_use]
    pub fn bucket(&self) -> Bucket {
        match self {
            Self::Exact | Self::Tolerant(_) => Bucket::Pass,
            Self::Supported(..) => Bucket::Supported,
            Self::Unverified | Self::Failed(_) => Bucket::Fail,
            Self::Provenance => Bucket::NotAnAssertion,
        }
    }

    /// The four visual states a citation renders in: verified exact, verified tolerant,
    /// supported, unverified. A failed citation is shown as unverified, never as confident wrong
    /// text (the idea taken from lq-ai's citation renderer).
    #[must_use]
    pub fn state(&self) -> VisualState {
        match self {
            Self::Exact => VisualState::VerifiedExact,
            Self::Tolerant(_) => VisualState::VerifiedTolerant,
            Self::Supported(..) => VisualState::Supported,
            Self::Unverified | Self::Failed(_) | Self::Provenance => VisualState::Unverified,
        }
    }

    fn to_term(&self) -> SyntaxTerm {
        let (status, method, confidence) = match self {
            Self::Exact => ("exact_match", None, Some(Confidence::FULL)),
            Self::Tolerant(c) => ("tolerant_match", None, Some(*c)),
            Self::Supported(m, c) => ("supported", Some(m.name()), Some(*c)),
            Self::Unverified => ("unverified", None, None),
            Self::Failed(FailReason::NeverRead) => ("failed", Some("never_read"), None),
            Self::Failed(FailReason::Verify(_)) => ("failed", Some("verify"), None),
            Self::Provenance => ("provenance", None, None),
        };
        let mut fields: Vec<(String, SyntaxTerm)> = vec![("status".into(), jstr(status))];
        if let Some(m) = method {
            fields.push(("method".into(), jstr(m)));
        }
        fields.push((
            "confidence".into(),
            confidence
                .map(|c| jnum(c.to_string()))
                .unwrap_or(SyntaxTerm::Nb),
        ));
        if let Self::Failed(FailReason::Verify(reason)) = self {
            fields.push(("reason".into(), jstr(reason.clone())));
        }
        SyntaxTerm::Bu(fields)
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, String> {
        let status = term
            .get("status")
            .and_then(SyntaxTerm::as_str)
            .ok_or("ledger: verdict missing status")?;
        let confidence = term
            .get("confidence")
            .and_then(SyntaxTerm::as_f64)
            .map(Confidence::from_value);
        let method = term.get("method").and_then(SyntaxTerm::as_str);
        Ok(match (status, method) {
            ("exact_match", _) => Self::Exact,
            ("tolerant_match", _) => {
                Self::Tolerant(confidence.unwrap_or(Confidence::TOLERANT_FLOOR))
            }
            ("supported", Some(m)) => Self::Supported(
                Method::from_name(m).ok_or_else(|| format!("ledger: unknown method {m}"))?,
                confidence.unwrap_or(Confidence::from_value(0.0)),
            ),
            ("unverified", _) => Self::Unverified,
            ("failed", Some("never_read")) => Self::Failed(FailReason::NeverRead),
            ("failed", Some("verify")) => Self::Failed(FailReason::Verify(
                term.get("reason")
                    .and_then(SyntaxTerm::as_str)
                    .unwrap_or_default()
                    .to_string(),
            )),
            (other, _) => return Err(format!("ledger: unknown verdict status {other}")),
        })
    }
}

/// The four states a citation renders in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualState {
    /// Verified byte for byte.
    VerifiedExact,
    /// Verified within the fold.
    VerifiedTolerant,
    /// Supported by a judge, not verbatim.
    Supported,
    /// Not verified: unverified or failed.
    Unverified,
}

impl VisualState {
    /// The wire name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::VerifiedExact => "verified_exact",
            Self::VerifiedTolerant => "verified_tolerant",
            Self::Supported => "supported",
            Self::Unverified => "unverified",
        }
    }
}

/// A gate bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bucket {
    /// Verbatim fidelity: exact or tolerant.
    Pass,
    /// Supported by a judge, labelled as such.
    Supported,
    /// Unverified or failed.
    Fail,
    /// Provenance only: not counted.
    NotAnAssertion,
}

/// Retrieval provenance of a passage: where it came from and when it was read.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Provenance {
    /// The system the passage came from, when it was not a local document.
    pub provider: Option<String>,
    /// Unix seconds, when known.
    pub retrieved_at: Option<u64>,
    /// The rank the retriever gave the passage, when it was retrieved.
    pub rank: Option<u64>,
}

impl Provenance {
    fn to_term(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            (
                "provider".into(),
                self.provider.clone().map(jstr).unwrap_or(SyntaxTerm::Nb),
            ),
            (
                "retrieved_at".into(),
                self.retrieved_at.map(jnum).unwrap_or(SyntaxTerm::Nb),
            ),
            ("rank".into(), self.rank.map(jnum).unwrap_or(SyntaxTerm::Nb)),
        ])
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, String> {
        Ok(Self {
            provider: term
                .get("provider")
                .and_then(SyntaxTerm::as_str)
                .map(str::to_string),
            retrieved_at: term.get("retrieved_at").and_then(SyntaxTerm::as_u64),
            rank: term.get("rank").and_then(SyntaxTerm::as_u64),
        })
    }
}

/// One passage of one turn: what was read, whether anything asserts it, and what the cascade
/// said. Carries the digest of a quote, never the quote.
#[derive(Clone, Debug, PartialEq)]
pub struct LedgerEntry {
    /// This entry's position in the matter's ledger: the index a `Cite` line names. Stable
    /// across replay, because replay applies the same lines in the same order.
    pub index: usize,
    /// The turn (assistant message) that brought the passage into context.
    pub turn: u64,
    /// The source coordinate — the `source_id` a [`Citation`] carries.
    pub source_id: String,
    /// What kind of source it is.
    pub source_kind: SourceKind,
    /// The byte range read, into the source text.
    pub byte_range: Option<(usize, usize)>,
    /// Digest of the cited quote ([`crate::memory::citation::quote_digest`]), once cited.
    pub quote_sha: Option<String>,
    /// Whether an assertion rests on this passage.
    pub cited: bool,
    /// What the cascade said, or `Provenance` while nothing asserts it.
    pub verdict: Verdict,
    /// Where the passage came from.
    pub provenance: Provenance,
}

impl LedgerEntry {
    /// Whether `range` lies inside what this entry read.
    #[must_use]
    pub fn covers(&self, source_id: &str, range: (usize, usize)) -> bool {
        self.source_id == source_id
            && self
                .byte_range
                .is_some_and(|(s, e)| s <= range.0 && range.1 <= e)
    }

    /// Render as a [`SyntaxTerm`] object.
    #[must_use]
    pub fn to_json(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            ("index".into(), jnum(self.index)),
            ("turn".into(), jnum(self.turn)),
            ("source_id".into(), jstr(self.source_id.clone())),
            ("source_kind".into(), jstr(self.source_kind.name())),
            (
                "byte_range".into(),
                self.byte_range
                    .map(|(s, e)| SyntaxTerm::Fourth(vec![jnum(s), jnum(e)]))
                    .unwrap_or(SyntaxTerm::Nb),
            ),
            (
                "quote_sha".into(),
                self.quote_sha.clone().map(jstr).unwrap_or(SyntaxTerm::Nb),
            ),
            ("cited".into(), SyntaxTerm::B(Atom::Bool(self.cited))),
            ("verdict".into(), self.verdict.to_term()),
            ("state".into(), jstr(self.verdict.state().name())),
            ("provenance".into(), self.provenance.to_term()),
        ])
    }

    /// The entry as JSON text.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        render_surface(&self.to_json(), Surface::Json)
    }
}

/// The gate's answer for one turn: derived from the ledger, never asserted.
#[derive(Clone, Debug, PartialEq)]
pub struct GateVerdict {
    /// `FiduciaryGrade` (every assertion PASS), `SupportedOnly` (no FAIL, some SUPPORTED) or
    /// `Flagged` (any FAIL).
    pub status: GateStatus,
    /// Entries in the PASS set.
    pub pass_count: usize,
    /// Entries in the SUPPORTED set.
    pub supported_count: usize,
    /// Entries in the FAIL set.
    pub fail_count: usize,
    /// PASS + SUPPORTED + FAIL.
    pub total_assertions: usize,
    /// Mean of the confidences the cascade recorded, when any.
    pub confidence: Option<f64>,
}

impl GateVerdict {
    /// Render as a [`SyntaxTerm`] object.
    #[must_use]
    pub fn to_json(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            ("gate_status".into(), jstr(self.status.name())),
            ("pass_count".into(), jnum(self.pass_count)),
            ("supported_count".into(), jnum(self.supported_count)),
            ("fail_count".into(), jnum(self.fail_count)),
            ("total_assertions".into(), jnum(self.total_assertions)),
            (
                "confidence".into(),
                self.confidence.map(jnum).unwrap_or(SyntaxTerm::Nb),
            ),
        ])
    }

    /// The verdict as JSON text.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        render_surface(&self.to_json(), Surface::Json)
    }
}

/// The gate's three answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateStatus {
    /// Every assertion is verbatim-fidelity verified.
    FiduciaryGrade,
    /// No assertion failed; at least one is supported rather than verbatim.
    SupportedOnly,
    /// At least one assertion is unverified or failed.
    Flagged,
}

impl GateStatus {
    /// The wire name.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::FiduciaryGrade => "fiduciary_grade",
            Self::SupportedOnly => "supported_only",
            Self::Flagged => "flagged",
        }
    }
}

/// A ledger line in the journal: a passage read, or an assertion laid on one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LedgerEvent {
    /// A passage was brought into context.
    Read {
        /// The matter (the accumulation scope).
        matter: String,
        /// The turn that read it.
        turn: u64,
        /// The source coordinate.
        source_id: String,
        /// What kind of source.
        source_kind: SourceKind,
        /// The byte range read.
        byte_range: Option<(usize, usize)>,
        /// Where it came from.
        provenance: Provenance,
    },
    /// A citation was laid on a passage. The writer records the decision it took — which read
    /// it rests on (`read_index`, the read's position in the matter's ledger), or that none
    /// covers it (`None`, `Failed(NeverRead)`) — and replay applies exactly that, never the
    /// current policy (journal contract 3).
    Cite {
        /// The matter.
        matter: String,
        /// The turn that cited it.
        turn: u64,
        /// The source coordinate.
        source_id: String,
        /// The cited byte range.
        byte_range: (usize, usize),
        /// Digest of the quote, never the quote.
        quote_sha: String,
        /// The index of the `Read` entry this rests on, when one covers the range.
        read_index: Option<usize>,
        /// What the cascade said.
        verdict: Verdict,
    },
}

impl LedgerEvent {
    /// The matter the line belongs to.
    #[must_use]
    pub fn matter(&self) -> &str {
        match self {
            Self::Read { matter, .. } | Self::Cite { matter, .. } => matter,
        }
    }

    /// The turn the line belongs to.
    #[must_use]
    pub fn turn(&self) -> u64 {
        match self {
            Self::Read { turn, .. } | Self::Cite { turn, .. } => *turn,
        }
    }

    /// Render as a [`SyntaxTerm`] object (nested under `ledger` on the journal line).
    #[must_use]
    pub fn to_term(&self) -> SyntaxTerm {
        fn range(r: Option<(usize, usize)>) -> SyntaxTerm {
            r.map(|(s, e)| SyntaxTerm::Fourth(vec![jnum(s), jnum(e)]))
                .unwrap_or(SyntaxTerm::Nb)
        }
        match self {
            Self::Read {
                matter,
                turn,
                source_id,
                source_kind,
                byte_range,
                provenance,
            } => SyntaxTerm::Bu(vec![
                ("kind".into(), jstr("read")),
                ("matter".into(), jstr(matter.clone())),
                ("turn".into(), jnum(*turn)),
                ("source_id".into(), jstr(source_id.clone())),
                ("source_kind".into(), jstr(source_kind.name())),
                ("byte_range".into(), range(*byte_range)),
                ("provenance".into(), provenance.to_term()),
            ]),
            Self::Cite {
                matter,
                turn,
                source_id,
                byte_range,
                quote_sha,
                read_index,
                verdict,
            } => SyntaxTerm::Bu(vec![
                ("kind".into(), jstr("cite")),
                ("matter".into(), jstr(matter.clone())),
                ("turn".into(), jnum(*turn)),
                ("source_id".into(), jstr(source_id.clone())),
                ("byte_range".into(), range(Some(*byte_range))),
                ("quote_sha".into(), jstr(quote_sha.clone())),
                (
                    "read_index".into(),
                    read_index.map(jnum).unwrap_or(SyntaxTerm::Nb),
                ),
                ("verdict".into(), verdict.to_term()),
            ]),
        }
    }

    /// Parse from the `ledger` object of a journal line.
    ///
    /// # Errors
    ///
    /// A string naming the missing or malformed field.
    pub fn from_term(term: &SyntaxTerm) -> Result<Self, String> {
        let kind = term
            .get("kind")
            .and_then(SyntaxTerm::as_str)
            .ok_or("ledger: missing kind")?;
        let matter = term
            .get("matter")
            .and_then(SyntaxTerm::as_str)
            .ok_or("ledger: missing matter")?
            .to_string();
        let turn = term
            .get("turn")
            .and_then(SyntaxTerm::as_u64)
            .ok_or("ledger: missing turn")?;
        let source_id = term
            .get("source_id")
            .and_then(SyntaxTerm::as_str)
            .ok_or("ledger: missing source_id")?
            .to_string();
        let range = |t: Option<&SyntaxTerm>| -> Result<Option<(usize, usize)>, String> {
            match t {
                None | Some(SyntaxTerm::Nb) => Ok(None),
                Some(SyntaxTerm::Fourth(pair)) if pair.len() == 2 => {
                    let s = pair[0]
                        .as_u64()
                        .ok_or("ledger: byte_range[0] is not a number")?;
                    let e = pair[1]
                        .as_u64()
                        .ok_or("ledger: byte_range[1] is not a number")?;
                    Ok(Some((s as usize, e as usize)))
                }
                Some(_) => Err("ledger: byte_range must be [start, end]".into()),
            }
        };
        match kind {
            "read" => {
                let source_kind = term
                    .get("source_kind")
                    .and_then(SyntaxTerm::as_str)
                    .and_then(SourceKind::from_name)
                    .ok_or("ledger: unknown source_kind")?;
                let byte_range = range(term.get("byte_range"))?;
                let provenance = term
                    .get("provenance")
                    .ok_or_else(|| "ledger: missing provenance".to_string())
                    .and_then(Provenance::from_term)?;
                Ok(Self::Read {
                    matter,
                    turn,
                    source_id,
                    source_kind,
                    byte_range,
                    provenance,
                })
            }
            "cite" => {
                let byte_range =
                    range(term.get("byte_range"))?.ok_or("ledger: a cite needs a byte_range")?;
                let quote_sha = term
                    .get("quote_sha")
                    .and_then(SyntaxTerm::as_str)
                    .ok_or("ledger: missing quote_sha")?
                    .to_string();
                let read_index = term
                    .get("read_index")
                    .and_then(SyntaxTerm::as_u64)
                    .map(|n| n as usize);
                let verdict =
                    Verdict::from_term(term.get("verdict").ok_or("ledger: missing verdict")?)?;
                Ok(Self::Cite {
                    matter,
                    turn,
                    source_id,
                    byte_range,
                    quote_sha,
                    read_index,
                    verdict,
                })
            }
            other => Err(format!("ledger: unknown kind {other}")),
        }
    }
}

/// The verification a citation is put through before it lands in the ledger.
pub trait Cascade {
    /// Verify `citation` against the text it claims to come from, and say which verdict.
    fn verify(&self, citation: &Citation, source_text: &str) -> Verdict;
}

/// The shipped cascade: the exact stage only. A text or page mismatch is `Unverified`; a
/// citation verification cannot run on is `Failed(Verify)`.
#[derive(Clone, Copy, Debug, Default)]
pub struct ExactOnly;

impl Cascade for ExactOnly {
    fn verify(&self, citation: &Citation, source_text: &str) -> Verdict {
        match crate::memory::citation::verify(citation, source_text) {
            Ok(()) => Verdict::Exact,
            Err(CitationError::TextMismatch { .. } | CitationError::PageRangeMismatch { .. }) => {
                Verdict::Unverified
            }
            Err(e) => Verdict::Failed(FailReason::Verify(e.to_string())),
        }
    }
}

/// The RAM-only control: a journal that keeps its lines in memory and reports itself
/// non-durable. Named so at every call site ([`CitationLedger::ephemeral`]); never for anything
/// that must survive a restart.
#[derive(Default)]
pub struct EphemeralJournal {
    events: Vec<JournalEvent>,
    seq: u64,
}

impl Journal for EphemeralJournal {
    fn path(&self) -> &std::path::Path {
        std::path::Path::new("")
    }

    fn replay(&mut self) -> Result<Vec<JournalEvent>, String> {
        Ok(self.events.clone())
    }

    fn append(&mut self, event: JournalEvent) -> Result<(u64, usize), String> {
        self.seq += 1;
        self.events.push(event);
        Ok((self.seq, 0))
    }

    fn is_durable(&self) -> bool {
        false
    }
}

/// The ledger of one matter: every passage read per turn, every assertion laid on one, and the
/// gate derived from them. Opened on the one journal, rebuilt from it.
pub struct CitationLedger {
    matter: String,
    journal: Box<dyn Journal>,
    entries: Vec<LedgerEntry>,
    turn: u64,
}

impl std::fmt::Debug for CitationLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CitationLedger")
            .field("matter", &self.matter)
            .field("durable", &self.is_durable())
            .field("turn", &self.turn)
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl CitationLedger {
    /// Open the ledger of `matter` on the canonical journal at `dir`, replaying the ledger
    /// lines the journal already holds for that matter.
    ///
    /// # Errors
    ///
    /// When the journal cannot be opened ([`KvlogJournal::open`]) or replayed.
    pub fn open(dir: &std::path::Path, matter: impl Into<String>) -> Result<Self, String> {
        let mut journal = KvlogJournal::open(dir, KVLOG_COLL)?;
        let events = journal.replay()?;
        let mut ledger = Self {
            matter: matter.into(),
            journal: Box::new(journal),
            entries: Vec::new(),
            turn: 0,
        };
        ledger.replay(&events);
        Ok(ledger)
    }

    /// The RAM-only ledger: same code path, a journal that does not survive the process.
    #[must_use]
    pub fn ephemeral(matter: impl Into<String>) -> Self {
        Self {
            matter: matter.into(),
            journal: Box::new(EphemeralJournal::default()),
            entries: Vec::new(),
            turn: 0,
        }
    }

    /// Start a turn and return its number. Turns count from 1.
    pub fn begin_turn(&mut self) -> u64 {
        self.turn += 1;
        self.turn
    }

    /// The matter this ledger is scoped to.
    #[must_use]
    pub fn matter(&self) -> &str {
        &self.matter
    }

    /// Every entry, in journal order.
    #[must_use]
    pub fn entries(&self) -> &[LedgerEntry] {
        &self.entries
    }

    /// The entries of one turn.
    #[must_use]
    pub fn entries_of(&self, turn: u64) -> Vec<&LedgerEntry> {
        self.entries.iter().filter(|e| e.turn == turn).collect()
    }

    /// Whether the ledger is backed by the durable journal.
    #[must_use]
    pub fn is_durable(&self) -> bool {
        self.journal.is_durable()
    }

    /// Record a passage brought into context this turn. Nothing asserts it yet. Returns the
    /// entry's index in this matter's ledger.
    ///
    /// Under the `ledger-skip-uncited` control this is a no-op: the mutant records a read only
    /// when a citation comes for it.
    ///
    /// # Errors
    ///
    /// When the journal refuses the line; the in-memory ledger is then unchanged.
    pub fn record_read(
        &mut self,
        source_id: impl Into<String>,
        source_kind: SourceKind,
        byte_range: Option<(usize, usize)>,
        provenance: Provenance,
    ) -> Result<usize, String> {
        if crate::mutant::active("ledger-skip-uncited") {
            return Ok(0);
        }
        let index = self.entries.len();
        self.commit(LedgerEvent::Read {
            matter: self.matter.clone(),
            turn: self.turn,
            source_id: source_id.into(),
            source_kind,
            byte_range,
            provenance,
        })?;
        Ok(index)
    }

    /// Record a citation laid this turn: run the cascade, find the read it rests on, and write
    /// the decision taken. The verdict lands on the read entry that covers the cited range (the
    /// latest such read of this matter); when no read covers it, the entry is
    /// `Failed(NeverRead)` and the gate flags the turn. A second citation on an already-cited
    /// read is a new entry, so one entry stays one assertion.
    ///
    /// Returns the verdict.
    ///
    /// # Errors
    ///
    /// When the journal refuses the line; the in-memory ledger is then unchanged.
    pub fn record_citation(
        &mut self,
        citation: &Citation,
        source_text: &str,
        cascade: &dyn Cascade,
        provenance: Provenance,
    ) -> Result<Verdict, String> {
        let verified = cascade.verify(citation, source_text);
        let turn = self.turn;
        let source_id = citation.source_id.clone();
        let range = citation.byte_range;
        let mut read_index = self.covering_read(&source_id, range);

        if read_index.is_none() && crate::mutant::active("ledger-skip-uncited") {
            // The mutant: a read appears only once something cites it.
            let index = self.entries.len();
            self.commit(LedgerEvent::Read {
                matter: self.matter.clone(),
                turn,
                source_id: source_id.clone(),
                source_kind: SourceKind::Document,
                byte_range: Some(range),
                provenance: provenance.clone(),
            })?;
            read_index = Some(index);
        }

        let verdict = match read_index {
            Some(_) => verified,
            None => Verdict::Failed(FailReason::NeverRead),
        };
        self.commit(LedgerEvent::Cite {
            matter: self.matter.clone(),
            turn,
            source_id,
            byte_range: range,
            quote_sha: citation.quote_sha.clone(),
            read_index,
            verdict: verdict.clone(),
        })?;
        Ok(verdict)
    }

    /// The index of the latest read of this matter that covers `range` of `source_id`.
    fn covering_read(&self, source_id: &str, range: (usize, usize)) -> Option<usize> {
        self.entries
            .iter()
            .filter(|e| e.covers(source_id, range))
            .max_by_key(|e| (e.turn, e.index))
            .map(|e| e.index)
    }

    /// Append one ledger line and, only once the journal has it, apply it.
    fn commit(&mut self, event: LedgerEvent) -> Result<(), String> {
        self.journal.append(JournalEvent::Ledger(event.clone()))?;
        self.apply(&event);
        Ok(())
    }

    /// Apply one ledger line as the writer decided it.
    fn apply(&mut self, event: &LedgerEvent) {
        match event {
            LedgerEvent::Read {
                turn,
                source_id,
                source_kind,
                byte_range,
                provenance,
                ..
            } => {
                let index = self.entries.len();
                self.entries.push(LedgerEntry {
                    index,
                    turn: *turn,
                    source_id: source_id.clone(),
                    source_kind: *source_kind,
                    byte_range: *byte_range,
                    quote_sha: None,
                    cited: false,
                    verdict: Verdict::Provenance,
                    provenance: provenance.clone(),
                });
                self.turn = self.turn.max(*turn);
            }
            LedgerEvent::Cite {
                turn,
                source_id,
                byte_range,
                quote_sha,
                read_index,
                verdict,
                ..
            } => {
                // The read the writer laid this on, when it exists and nothing has asserted it.
                let free = read_index.and_then(|i| {
                    self.entries
                        .get_mut(i)
                        .filter(|e| e.source_id == *source_id && !e.cited)
                });
                match free {
                    Some(entry) => {
                        entry.cited = true;
                        entry.quote_sha = Some(quote_sha.clone());
                        entry.verdict = verdict.clone();
                    }
                    None => {
                        // Either the passage was never read (the writer said so), or the read
                        // is already an assertion: a new entry, carrying the read's own extent
                        // and provenance when there is one.
                        let read = read_index.and_then(|i| self.entries.get(i));
                        let index = self.entries.len();
                        self.entries.push(LedgerEntry {
                            index,
                            turn: *turn,
                            source_id: source_id.clone(),
                            source_kind: read.map_or(SourceKind::Document, |r| r.source_kind),
                            byte_range: Some(
                                read.map_or(*byte_range, |r| r.byte_range.unwrap_or(*byte_range)),
                            ),
                            quote_sha: Some(quote_sha.clone()),
                            cited: true,
                            verdict: verdict.clone(),
                            provenance: read.map(|r| r.provenance.clone()).unwrap_or_default(),
                        });
                    }
                }
                self.turn = self.turn.max(*turn);
            }
        }
    }

    /// Rebuild this matter's part of the ledger from journal events. Lines of other matters
    /// are skipped; non-ledger lines are ignored.
    fn replay(&mut self, events: &[JournalEvent]) {
        for event in events {
            if let JournalEvent::Ledger(line) = event {
                if line.matter() == self.matter {
                    self.apply(line);
                }
            }
        }
    }

    /// The gate for `turn`, derived from the ledger: PASS (exact, tolerant), SUPPORTED (a
    /// judge), FAIL (unverified, failed); provenance-only reads are not assertions and are not
    /// counted. Under the `gate-ignore-failed` control failed entries are skipped, which is
    /// the defect the control exists to expose.
    #[must_use]
    pub fn gate(&self, turn: u64) -> GateVerdict {
        let (mut pass, mut supported, mut fail) = (0usize, 0usize, 0usize);
        let mut confidences: Vec<f64> = Vec::new();
        for entry in &self.entries {
            if entry.turn != turn || !entry.cited {
                continue;
            }
            match entry.verdict.bucket() {
                Bucket::Pass => pass += 1,
                Bucket::Supported => supported += 1,
                Bucket::Fail => {
                    if crate::mutant::active("gate-ignore-failed") {
                        continue;
                    }
                    fail += 1;
                }
                Bucket::NotAnAssertion => continue,
            }
            if let Some(c) = entry.verdict.confidence() {
                confidences.push(c);
            }
        }
        let status = if fail > 0 {
            GateStatus::Flagged
        } else if supported > 0 {
            GateStatus::SupportedOnly
        } else {
            GateStatus::FiduciaryGrade
        };
        GateVerdict {
            status,
            pass_count: pass,
            supported_count: supported,
            fail_count: fail,
            total_assertions: pass + supported + fail,
            confidence: if confidences.is_empty() {
                None
            } else {
                Some(confidences.iter().sum::<f64>() / confidences.len() as f64)
            },
        }
    }

    /// The ledger as JSON text: the matter, the gate of every turn and every entry — the
    /// one-click trace's data, with no passage text in it.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        let mut turns: Vec<SyntaxTerm> = Vec::new();
        for turn in 1..=self.turn {
            turns.push(SyntaxTerm::Bu(vec![
                ("turn".into(), jnum(turn)),
                ("gate".into(), self.gate(turn).to_json()),
            ]));
        }
        let doc = SyntaxTerm::Bu(vec![
            ("matter".into(), jstr(self.matter.clone())),
            (
                "durable".into(),
                SyntaxTerm::B(Atom::Bool(self.is_durable())),
            ),
            ("turns".into(), SyntaxTerm::Fourth(turns)),
            (
                "entries".into(),
                SyntaxTerm::Fourth(self.entries.iter().map(LedgerEntry::to_json).collect()),
            ),
        ]);
        render_surface(&doc, Surface::Json)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::citation::{cite_range, quote_digest, SourceInfo};
    use crate::memory::journal::{parse_event_json, render_event_v3};
    use std::path::PathBuf;

    /// SYNTHETIC two-page agreement with page markers, in the shape a converted document carries.
    const AGREEMENT: &str = "\
<!-- page 1 -->
# Supply Agreement

The Supplier warrants that it has full authority to enter into this agreement.
The Supplier maintains a documented information security programme.
<!-- page 2 -->
## Liability

The Supplier's liability under this agreement is capped at the fees paid in the prior twelve months.
The Customer may terminate for convenience on ninety days' written notice.
";

    const WARRANTY: &str =
        "The Supplier warrants that it has full authority to enter into this agreement.";
    const SECURITY: &str = "The Supplier maintains a documented information security programme.";
    const CAP: &str =
        "The Supplier's liability under this agreement is capped at the fees paid in the prior twelve months.";
    const TERMINATION: &str =
        "The Customer may terminate for convenience on ninety days' written notice.";

    fn range_of(text: &str, needle: &str) -> (usize, usize) {
        let start = text.find(needle).expect("fixture sentence is present");
        (start, start + needle.len())
    }

    fn cite(doc: &str, needle: &str, source_id: &str) -> Citation {
        cite_range(
            doc,
            &SourceInfo::new(source_id),
            range_of(doc, needle),
            Vec::new(),
        )
        .expect("a clean range cites")
    }

    /// A scratch dir under the crate's own `target/`, never `/tmp` (the journal tests' rule).
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("citation-ledger-test-stores")
            .join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Turn 1 reads three passages: the warranty, the security programme and the liability cap.
    fn read_three(ledger: &mut CitationLedger) {
        ledger.begin_turn();
        ledger
            .record_read(
                "agr-1",
                SourceKind::Document,
                Some(range_of(AGREEMENT, WARRANTY)),
                Provenance::default(),
            )
            .unwrap();
        ledger
            .record_read(
                "agr-1",
                SourceKind::Document,
                Some(range_of(AGREEMENT, SECURITY)),
                Provenance::default(),
            )
            .unwrap();
        ledger
            .record_read(
                "agr-2",
                SourceKind::External,
                Some(range_of(AGREEMENT, CAP)),
                Provenance {
                    provider: Some("registry".into()),
                    retrieved_at: Some(1_700_000_000),
                    rank: Some(1),
                },
            )
            .unwrap();
    }

    #[test]
    fn a_confidence_is_basis_points_so_a_line_compares_and_replays_exactly() {
        assert_eq!(Confidence::from_value(1.0), Confidence::FULL);
        assert_eq!(Confidence::from_ratio(95.0), Confidence::TOLERANT_FLOOR);
        assert_eq!(Confidence::from_ratio(97.0), Confidence(9_700));
        assert_eq!(
            Confidence::from_value(1.5),
            Confidence::FULL,
            "clamped above"
        );
        assert_eq!(Confidence::from_value(-0.5), Confidence(0), "clamped below");
        assert_eq!(Confidence(9_700).value(), 0.97);
        assert_eq!(Confidence(9_600).to_string(), "0.9600");
        assert!(Confidence(9_500) < Confidence(9_600));
    }

    #[test]
    fn an_exact_citation_at_the_source_offsets_passes_and_the_turn_is_fiduciary_grade() {
        let mut ledger = CitationLedger::ephemeral("matter-1");
        read_three(&mut ledger);
        let citation = cite(AGREEMENT, WARRANTY, "agr-1");
        let verdict = ledger
            .record_citation(&citation, AGREEMENT, &ExactOnly, Provenance::default())
            .unwrap();
        assert_eq!(verdict, Verdict::Exact);
        let cited: Vec<_> = ledger.entries().iter().filter(|e| e.cited).collect();
        assert_eq!(
            cited.len(),
            1,
            "one assertion, laid on the read that covers it"
        );
        assert_eq!(
            cited[0].quote_sha.as_deref(),
            Some(quote_digest(WARRANTY).as_str())
        );
        assert_eq!(cited[0].verdict.state(), VisualState::VerifiedExact);
        let gate = ledger.gate(1);
        assert_eq!(gate.status, GateStatus::FiduciaryGrade);
        assert_eq!(
            (gate.pass_count, gate.supported_count, gate.fail_count),
            (1, 0, 0)
        );
        assert_eq!(
            gate.total_assertions, 1,
            "reads nobody cites are not assertions"
        );
        assert_eq!(gate.confidence, Some(1.0));
    }

    #[test]
    fn every_passage_read_is_recorded_not_only_cited() {
        let mut ledger = CitationLedger::ephemeral("matter-1");
        read_three(&mut ledger);
        let citation = cite(AGREEMENT, CAP, "agr-2");
        ledger
            .record_citation(&citation, AGREEMENT, &ExactOnly, Provenance::default())
            .unwrap();
        let entries = ledger.entries();
        assert_eq!(
            entries.len(),
            3,
            "three passages were read, three are recorded"
        );
        let uncited: Vec<_> = entries.iter().filter(|e| !e.cited).collect();
        assert_eq!(
            uncited.len(),
            2,
            "the warranty and the security programme were read and not cited"
        );
        assert!(uncited.iter().all(|e| e.verdict == Verdict::Provenance));
        assert_eq!(uncited[0].byte_range, Some(range_of(AGREEMENT, WARRANTY)));
        assert_eq!(uncited[1].byte_range, Some(range_of(AGREEMENT, SECURITY)));
        assert_eq!(ledger.gate(1).total_assertions, 1);
    }

    #[test]
    fn a_citation_whose_passage_was_never_read_fails_the_gate() {
        let mut ledger = CitationLedger::ephemeral("matter-1");
        read_three(&mut ledger);
        // The termination clause is in the document but was never brought into context.
        let citation = cite(AGREEMENT, TERMINATION, "agr-1");
        let verdict = ledger
            .record_citation(&citation, AGREEMENT, &ExactOnly, Provenance::default())
            .unwrap();
        assert_eq!(verdict, Verdict::Failed(FailReason::NeverRead));
        let gate = ledger.gate(1);
        assert_eq!(gate.status, GateStatus::Flagged);
        assert_eq!(gate.fail_count, 1);
        let failed = ledger.entries().iter().find(|e| e.cited).unwrap();
        assert_eq!(
            failed.verdict.state(),
            VisualState::Unverified,
            "a failed citation is shown as unverified"
        );
        assert_eq!(
            failed.provenance,
            Provenance::default(),
            "an unread passage has no retrieval provenance"
        );
    }

    #[test]
    fn a_quote_that_is_not_in_the_source_at_those_offsets_is_unverified() {
        let mut ledger = CitationLedger::ephemeral("matter-1");
        ledger.begin_turn();
        let read = range_of(AGREEMENT, WARRANTY);
        ledger
            .record_read(
                "agr-1",
                SourceKind::Document,
                Some(read),
                Provenance::default(),
            )
            .unwrap();
        // The model's quote: the same sentence with one word changed, at the source offsets.
        let mut citation = cite(AGREEMENT, WARRANTY, "agr-1");
        citation.quote =
            "The Supplier warrants that it has full authority to terminate this agreement.".into();
        let verdict = ledger
            .record_citation(&citation, AGREEMENT, &ExactOnly, Provenance::default())
            .unwrap();
        assert_eq!(verdict, Verdict::Unverified);
        assert_eq!(ledger.gate(1).status, GateStatus::Flagged);
        assert_eq!(ledger.gate(1).fail_count, 1);
    }

    /// A cascade that answers what it is told, to exercise the buckets the shipped cascade
    /// cannot reach yet (the tolerant stage and the judge land behind the same seam).
    struct Scripted(Verdict);

    impl Cascade for Scripted {
        fn verify(&self, _: &Citation, _: &str) -> Verdict {
            self.0.clone()
        }
    }

    #[test]
    fn tolerant_and_supported_verdicts_bucket_through_the_cascade_seam() {
        let mut ledger = CitationLedger::ephemeral("matter-1");
        read_three(&mut ledger);
        let tolerant = Scripted(Verdict::Tolerant(Confidence::from_ratio(97.0)));
        let supported = Scripted(Verdict::Supported(
            Method::ParaphraseJudge,
            Confidence::from_value(0.9),
        ));
        let v1 = ledger
            .record_citation(
                &cite(AGREEMENT, WARRANTY, "agr-1"),
                AGREEMENT,
                &tolerant,
                Provenance::default(),
            )
            .unwrap();
        let v2 = ledger
            .record_citation(
                &cite(AGREEMENT, SECURITY, "agr-1"),
                AGREEMENT,
                &supported,
                Provenance::default(),
            )
            .unwrap();
        assert_eq!(v1, Verdict::Tolerant(Confidence(9_700)));
        assert_eq!(
            v2,
            Verdict::Supported(Method::ParaphraseJudge, Confidence(9_000))
        );
        let gate = ledger.gate(1);
        assert_eq!(
            gate.status,
            GateStatus::SupportedOnly,
            "supported is not verbatim: labelled, not failed"
        );
        assert_eq!(
            (gate.pass_count, gate.supported_count, gate.fail_count),
            (1, 1, 0)
        );
        assert!(
            (gate.confidence.unwrap() - 0.935).abs() < 1e-9,
            "the mean of the recorded confidences"
        );
        let states: Vec<_> = ledger
            .entries()
            .iter()
            .filter(|e| e.cited)
            .map(|e| e.verdict.state())
            .collect();
        assert_eq!(
            states,
            vec![VisualState::VerifiedTolerant, VisualState::Supported]
        );
    }

    #[test]
    fn a_second_citation_of_the_same_read_is_a_second_assertion_and_turns_are_gated_apart() {
        let mut ledger = CitationLedger::ephemeral("matter-1");
        read_three(&mut ledger);
        ledger
            .record_citation(
                &cite(AGREEMENT, WARRANTY, "agr-1"),
                AGREEMENT,
                &ExactOnly,
                Provenance::default(),
            )
            .unwrap();
        // Turn 2 reads nothing new but cites the warranty again, with a judge's support.
        assert_eq!(ledger.begin_turn(), 2);
        let v = ledger
            .record_citation(
                &cite(AGREEMENT, WARRANTY, "agr-1"),
                AGREEMENT,
                &Scripted(Verdict::Supported(
                    Method::EnsembleMajority,
                    Confidence::from_value(0.8),
                )),
                Provenance::default(),
            )
            .unwrap();
        assert_eq!(
            v,
            Verdict::Supported(Method::EnsembleMajority, Confidence(8_000))
        );
        assert_eq!(ledger.entries().len(), 4, "one entry stays one assertion");
        assert_eq!(ledger.gate(1).status, GateStatus::FiduciaryGrade);
        assert_eq!(ledger.gate(2).status, GateStatus::SupportedOnly);
        assert_eq!(ledger.entries_of(2).len(), 1);
        let again = ledger.entries_of(2)[0];
        assert_eq!(
            again.byte_range,
            Some(range_of(AGREEMENT, WARRANTY)),
            "the new assertion keeps the read's extent"
        );
    }

    #[test]
    fn the_ledger_line_carries_the_digest_and_never_the_quote() {
        let mut ledger = CitationLedger {
            matter: "matter-1".into(),
            journal: Box::new(EphemeralJournal::default()),
            entries: Vec::new(),
            turn: 0,
        };
        assert!(
            !ledger.is_durable(),
            "the control is named non-durable at the call site"
        );
        ledger.begin_turn();
        let citation = cite(AGREEMENT, WARRANTY, "agr-1");
        ledger
            .record_read(
                "agr-1",
                SourceKind::Document,
                Some(range_of(AGREEMENT, WARRANTY)),
                Provenance::default(),
            )
            .unwrap();
        ledger
            .record_citation(&citation, AGREEMENT, &ExactOnly, Provenance::default())
            .unwrap();
        // The no-raw-payload guarantee (ADR 0018 D5): render every line the ledger wrote and
        // look for the quote's words.
        let events = ledger.journal.replay().unwrap();
        let lines: Vec<String> = events
            .iter()
            .filter_map(|e| match e {
                JournalEvent::Ledger(line) => {
                    Some(render_event_v3(1, 0, &JournalEvent::Ledger(line.clone())))
                }
                _ => None,
            })
            .collect();
        assert_eq!(lines.len(), 2, "a read line and a cite line");
        for line in &lines {
            assert!(
                !line.contains("full authority"),
                "the quote's words never do: {line}"
            );
        }
        assert!(lines[0].contains("\"kind\":\"read\"") && !lines[0].contains(&citation.quote_sha));
        assert!(lines[1].contains("\"kind\":\"cite\""));
        assert!(
            lines[1].contains(&citation.quote_sha),
            "the digest travels: {}",
            lines[1]
        );
    }

    #[test]
    fn ledger_lines_round_trip_through_the_journal_format() {
        let events = [
            LedgerEvent::Read {
                matter: "m".into(),
                turn: 1,
                source_id: "s".into(),
                source_kind: SourceKind::External,
                byte_range: Some((3, 9)),
                provenance: Provenance {
                    provider: Some("p".into()),
                    retrieved_at: Some(7),
                    rank: None,
                },
            },
            LedgerEvent::Read {
                matter: "m".into(),
                turn: 1,
                source_id: "t".into(),
                source_kind: SourceKind::Tool,
                byte_range: None,
                provenance: Provenance::default(),
            },
            LedgerEvent::Cite {
                matter: "m".into(),
                turn: 1,
                source_id: "s".into(),
                byte_range: (3, 9),
                quote_sha: "abc".into(),
                read_index: Some(0),
                verdict: Verdict::Tolerant(Confidence(9_600)),
            },
            LedgerEvent::Cite {
                matter: "m".into(),
                turn: 2,
                source_id: "s".into(),
                byte_range: (20, 24),
                quote_sha: "def".into(),
                read_index: None,
                verdict: Verdict::Failed(FailReason::NeverRead),
            },
            LedgerEvent::Cite {
                matter: "m".into(),
                turn: 2,
                source_id: "s".into(),
                byte_range: (1, 2),
                quote_sha: "ghi".into(),
                read_index: Some(0),
                verdict: Verdict::Failed(FailReason::Verify("off a char boundary".into())),
            },
            LedgerEvent::Cite {
                matter: "m".into(),
                turn: 3,
                source_id: "s".into(),
                byte_range: (1, 2),
                quote_sha: "jkl".into(),
                read_index: Some(0),
                verdict: Verdict::Supported(Method::EnsembleStrict, Confidence(7_500)),
            },
        ];
        for (i, event) in events.iter().enumerate() {
            let line = render_event_v3(i as u64 + 1, 0, &JournalEvent::Ledger(event.clone()));
            let parsed =
                parse_event_json(&line).unwrap_or_else(|e| panic!("line {} parses: {e}", i + 1));
            assert_eq!(
                parsed,
                JournalEvent::Ledger(event.clone()),
                "line {} round-trips",
                i + 1
            );
            assert_eq!(parsed.id(), None, "a ledger line allocates no record id");
        }
        assert_eq!(
            LedgerEvent::from_term(&events[0].to_term()).unwrap(),
            events[0]
        );
        assert!(LedgerEvent::from_term(&SyntaxTerm::Nb).is_err());
        // Replaying the same lines rebuilds the same ledger, turn by turn.
        let mut ledger = CitationLedger {
            matter: "m".into(),
            journal: Box::new(EphemeralJournal::default()),
            entries: Vec::new(),
            turn: 0,
        };
        ledger.replay(
            &events
                .iter()
                .cloned()
                .map(JournalEvent::Ledger)
                .collect::<Vec<_>>(),
        );
        assert_eq!(
            ledger.entries().len(),
            5,
            "two reads and three assertions of their own"
        );
        assert_eq!(ledger.gate(1).status, GateStatus::FiduciaryGrade);
        assert_eq!(ledger.gate(2).status, GateStatus::Flagged);
        assert_eq!(ledger.gate(3).status, GateStatus::SupportedOnly);
        let third = ledger.entries_of(3)[0];
        assert_eq!(
            third.source_kind,
            SourceKind::External,
            "a later assertion keeps the read's kind"
        );
        assert_eq!(third.provenance.provider.as_deref(), Some("p"));
    }

    #[test]
    fn the_ledger_survives_a_restart_on_the_journal_and_the_ephemeral_control_does_not() {
        let dir = scratch_dir("restart");
        let citation = cite(AGREEMENT, WARRANTY, "agr-1");
        let before = {
            let mut ledger = CitationLedger::open(&dir, "matter-1").unwrap();
            assert!(ledger.is_durable());
            read_three(&mut ledger);
            ledger
                .record_citation(&citation, AGREEMENT, &ExactOnly, Provenance::default())
                .unwrap();
            (ledger.entries().to_vec(), ledger.gate(1))
        };
        // The restart: a new process opens the same directory and replays the journal.
        let mut after = CitationLedger::open(&dir, "matter-1").unwrap();
        assert_eq!(
            after.entries(),
            before.0.as_slice(),
            "every passage read is back"
        );
        assert_eq!(
            after.gate(1),
            before.1,
            "and the gate derives the same verdict"
        );
        assert_eq!(after.entries().len(), 3);
        // A citation laid after the restart rests on the read recorded before it.
        let v = after
            .record_citation(&citation, AGREEMENT, &ExactOnly, Provenance::default())
            .unwrap();
        assert_eq!(
            v,
            Verdict::Exact,
            "the read before the restart still covers it"
        );
        assert_eq!(
            after.entries().len(),
            4,
            "and it is a new assertion on that read"
        );
        // Another matter's ledger on the same journal is empty: scoping holds across a restart.
        let other = CitationLedger::open(&dir, "matter-2").unwrap();
        assert!(other.entries().is_empty());
        // The control: the ephemeral ledger does not survive. Its process "restarts" (a new
        // instance) and nothing is there, which is why nothing durable may use it.
        let restarted_control = CitationLedger::ephemeral("matter-1");
        assert!(!restarted_control.is_durable());
        assert!(
            restarted_control.entries().is_empty(),
            "the in-memory ledger lost every passage"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_ledger_line_is_isolated_and_the_next_write_lands() {
        let dir = scratch_dir("torn");
        let citation = cite(AGREEMENT, WARRANTY, "agr-1");
        {
            let mut ledger = CitationLedger::open(&dir, "matter-1").unwrap();
            ledger.begin_turn();
            ledger
                .record_read(
                    "agr-1",
                    SourceKind::Document,
                    Some(range_of(AGREEMENT, WARRANTY)),
                    Provenance::default(),
                )
                .unwrap();
            ledger
                .record_citation(&citation, AGREEMENT, &ExactOnly, Provenance::default())
                .unwrap();
        }
        // Tear the tail the way a crash mid-write does.
        let aof = dir.join(format!("{KVLOG_COLL}.kvlog"));
        let bytes = std::fs::read(&aof).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        std::fs::write(&aof, &bytes[..bytes.len() - 7]).unwrap();
        let mut ledger = CitationLedger::open(&dir, "matter-1").unwrap();
        assert_eq!(
            ledger.entries().len(),
            1,
            "the torn cite line is dropped, the read survives"
        );
        ledger.begin_turn();
        ledger
            .record_read(
                "agr-1",
                SourceKind::Document,
                Some(range_of(AGREEMENT, SECURITY)),
                Provenance::default(),
            )
            .unwrap();
        let reopened = CitationLedger::open(&dir, "matter-1").unwrap();
        assert_eq!(
            reopened.entries().len(),
            2,
            "and the write after the tear is on disk"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_trace_json_names_the_matter_the_turns_the_entries_and_the_gate() {
        let mut ledger = CitationLedger::ephemeral("matter-1");
        read_three(&mut ledger);
        ledger
            .record_citation(
                &cite(AGREEMENT, CAP, "agr-2"),
                AGREEMENT,
                &ExactOnly,
                Provenance::default(),
            )
            .unwrap();
        let json = ledger.to_json_string();
        for needle in [
            "\"matter\":\"matter-1\"",
            "\"durable\":false",
            "\"gate_status\":\"fiduciary_grade\"",
            "\"source_kind\":\"external\"",
            "\"state\":\"verified_exact\"",
        ] {
            assert!(json.contains(needle), "{needle} is in the trace: {json}");
        }
        assert!(
            !json.contains("capped at"),
            "the trace carries no passage text"
        );
    }
}

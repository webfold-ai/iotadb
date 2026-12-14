//! The AI bill-of-materials (BOM) types `DatasetStore::render_bom` (in `iotadb/mod.rs`) seals —
//! ported (not verbatim-whole-file; see below) from `modelfold::vision::corpus` (2026-08-19) so
//! `iotadb/mod.rs` — compiled unconditionally under plain `native` — stops forcing a
//! `native`-only bedrock consumer (e.g. `hosting-runtime`) to compile the rest of `modelfold`.
//!
//! `modelfold::vision::corpus` itself has **zero intra-`modelfold` imports** — only
//! `wirefold::{codec::syntax::*, crypto::{blake3, to_hex}, Table, Term}` and `std::fmt`, all of
//! which `bedrock` already depends on directly (`hashtrinity` is a mandatory dependency with the
//! `codec`+`derive` features this needs already enabled — see `Cargo.toml`). That makes it a
//! self-contained unit exactly like `modelfold::auto::{switchyard, guard}` were.
//!
//! **Unlike that port, this one is a subset, not the whole 777-line file.** `iotadb` only ever
//! constructs and reads [`BomArtifact`] plus the input types `render_bom` takes
//! (`ArtifactKind`, `BomInput`, `BomCode`, `BomModel`, `BomEnvironment`, `BomEvidence`) and calls
//! [`bom_from_log`] on a [`CorpusLogEntry`] trail — confirmed by grepping every
//! `modelfold::vision::corpus::` touchpoint in `iotadb/mod.rs` before porting. The source file
//! also carries a much larger, unused-by-`iotadb` apparatus that stays in `modelfold`:
//! `MediaRef`, `DatasetRevision`, `FieldKind`/`FieldSchema`/`schema_digest` (a general corpus
//! schema catalog), `BomHashMismatch`/`BomVerificationReport`/`BomStore`/`verify_reproduction`
//! (a reproduction-closure verifier explicitly written, per its own doc comment, to let
//! `modelfold` depend on neither `bedrock` NOR any concrete store — `bedrock::iotadb::DatasetStore`
//! is only its *documented* natural implementor, never an actual coupling), and
//! `CorpusCatalog`/`CorpusDataset`. None of that is reachable from `iotadb/mod.rs` today; porting
//! it here would just be dead weight and a second copy of a subsystem `iotadb` doesn't use.
//!
//! Not part of `iotadb`'s persisted format: `render_bom` computes a fresh [`BomArtifact`] from the
//! dataset's live Lorelake revision log on every call and returns it to the caller — it is never
//! written back into the `Lorelake` store by `iotadb` itself (confirmed by reading
//! `DatasetStore::render_bom` end to end: the only store interaction is `self.log(id)`, a read).
//! Serialization (`to_json`/`from_json`) exists on the type for the caller's own use, not for any
//! on-disk compatibility `iotadb` promises — so porting this type carries no wire-format risk,
//! same conclusion as the `Codebook` port in `iotadb/codebook.rs`.

use wirefold::codec::syntax::{parse_surface, render_surface, AsTerm, Surface};
use wirefold::crypto::{blake3, to_hex};
use wirefold::Term;

use std::fmt;

/// Identifies the broad artifact a BOM describes.
#[derive(Clone, Debug, PartialEq, Eq, Term)]
pub enum ArtifactKind {
    /// A dataset revision (manifest of samples + media refs).
    Dataset,
    /// A single media asset (image, video frame, audio clip, document, volume slice).
    Media,
    /// A named label field revision.
    Labels,
    /// A model or checkpoint artifact.
    Model,
    /// A run (inference, embedding, projection, evaluation) result.
    Run,
    /// An evaluation report.
    Evaluation,
    /// An export artifact.
    Export,
    /// A code or transform revision referenced by a run.
    Code,
}

/// One input revision a BOM artifact derives from.
#[derive(Clone, Debug, PartialEq, Term)]
pub struct BomInput {
    /// Input revision content hash.
    pub revision_id: String,
    /// What kind of artifact the input is.
    pub kind: ArtifactKind,
    /// BLAKE3 of the input artifact's bytes.
    pub digest: String,
}

/// A code or transform revision applied to produce a BOM artifact.
#[derive(Clone, Debug, PartialEq, Eq, Term)]
pub struct BomCode {
    /// Code/transform name.
    pub name: String,
    /// Code revision content hash.
    pub revision_id: String,
    /// Optional code role (preprocess, augment, lift, trainer, evaluator).
    pub role: Option<String>,
}

/// Model identity recorded by a BOM.
#[derive(Clone, Debug, PartialEq, Eq, Term)]
pub struct BomModel {
    /// Model name.
    pub name: String,
    /// Model/checkpoint revision.
    pub revision: String,
    /// Optional checkpoint or registry URI.
    pub uri: Option<String>,
}

/// Runtime environment recorded by a BOM.
#[derive(Clone, Debug, PartialEq, Term)]
pub struct BomEnvironment {
    /// Evaluator or application revision.
    pub runtime: String,
    /// Operating-system identity.
    pub operating_system: String,
    /// CPU architecture.
    pub architecture: String,
    /// Optional accelerator identity.
    pub accelerator: Option<String>,
    /// Wall-clock duration of the producing run, nanoseconds.
    pub wall_time_ns: Option<u64>,
    /// Peak resident set size, bytes.
    pub peak_rss_bytes: Option<u64>,
    /// Peak accelerator memory, bytes.
    pub peak_vram_bytes: Option<u64>,
}

/// One attestation step in a BOM: who, when, why, on which revision.
#[derive(Clone, Debug, PartialEq, Term)]
pub struct BomAttestation {
    /// Attesting actor.
    pub author: String,
    /// Attestation time, Unix epoch nanoseconds.
    pub timestamp_ns: i64,
    /// Why this step was performed.
    pub message: String,
    /// The revision this attestation applies to.
    pub revision_id: String,
}

/// Quality/runtime evidence for one step in a BOM.
#[derive(Clone, Debug, PartialEq, Term)]
pub struct BomEvidence {
    /// Evidence kind, e.g. `ap`, `cer`, `auc`, `latency`.
    pub metric: String,
    /// Measured value.
    pub value: f64,
    /// Optional named reference the value is compared against.
    pub reference: Option<String>,
    /// Optional tolerance applied to the comparison.
    pub tolerance: Option<f64>,
    /// The revision this evidence was measured on.
    pub revision_id: String,
}

/// Deterministic, machine-readable AI bill of materials for one artifact.
///
/// `revision_id` (with `artifact_kind`) identifies the artifact; `inputs` closes over its parent
/// revisions; `code` the transforms applied; `attestation` the who/when/why trail; `evidence` the
/// measured quality and runtime. `content_hash` is the BLAKE3 of the canonical JSON with that
/// field cleared — identical BOMs hash identically and are deduplicated by the DVC store.
#[derive(Clone, Debug, PartialEq, Term)]
pub struct BomArtifact {
    /// Artifact schema identity.
    pub schema: String,
    /// Artifact schema version.
    pub schema_version: u64,
    /// Artifact identity (stable id or content hash).
    pub artifact_id: String,
    /// What kind of artifact this is.
    pub artifact_kind: ArtifactKind,
    /// Content hash of this artifact's bytes (dataset manifest, checkpoint, result).
    pub revision_id: String,
    /// Creation time, Unix epoch nanoseconds.
    pub created_at_ns: Option<i64>,
    /// Parent/input revisions.
    pub inputs: Vec<BomInput>,
    /// Code or transform revisions applied.
    pub code: Vec<BomCode>,
    /// Optional model identity.
    pub model: Option<BomModel>,
    /// Optional runtime environment and measurements.
    pub environment: Option<BomEnvironment>,
    /// Who/when/why attestation trail, oldest first.
    pub attestation: Vec<BomAttestation>,
    /// Quality and runtime evidence.
    pub evidence: Vec<BomEvidence>,
    /// Licenses declared across the closure.
    pub licenses: Vec<String>,
    /// BLAKE3 of canonical JSON with this field set to the empty string.
    pub content_hash: String,
}

impl BomArtifact {
    /// Creates and seals a version-one artifact.
    #[allow(clippy::too_many_arguments)] // the BOM's fields are all caller-supplied, one each
    pub fn new(
        artifact_id: String,
        artifact_kind: ArtifactKind,
        revision_id: String,
        created_at_ns: Option<i64>,
        inputs: Vec<BomInput>,
        code: Vec<BomCode>,
        model: Option<BomModel>,
        environment: Option<BomEnvironment>,
        attestation: Vec<BomAttestation>,
        evidence: Vec<BomEvidence>,
        licenses: Vec<String>,
    ) -> Self {
        let mut artifact = Self {
            schema: "modelfold.corpus.bom".into(),
            schema_version: 1,
            artifact_id,
            artifact_kind,
            revision_id,
            created_at_ns,
            inputs,
            code,
            model,
            environment,
            attestation,
            evidence,
            licenses,
            content_hash: String::new(),
        };
        artifact.content_hash = artifact.expected_content_hash();
        artifact
    }

    /// Renders deterministic compact JSON using the universal `Term` codec.
    pub fn to_json(&self) -> String {
        render_surface(&self.to_term(), Surface::Json)
    }

    /// Parses and verifies a BOM JSON document.
    pub fn from_json(json: &str) -> Result<Self, CorpusError> {
        let term =
            parse_surface(Surface::Json, json).map_err(|error| CorpusError::Codec(error.msg))?;
        let artifact =
            <Self as AsTerm>::from_term(&term).map_err(|error| CorpusError::Shape(error.msg))?;
        if artifact.content_hash != artifact.expected_content_hash() {
            return Err(CorpusError::ContentHashMismatch);
        }
        Ok(artifact)
    }

    /// Recomputes the canonical payload hash.
    pub fn expected_content_hash(&self) -> String {
        let mut payload = self.clone();
        payload.content_hash.clear();
        to_hex(&blake3(
            render_surface(&payload.to_term(), Surface::Json).as_bytes(),
        ))
    }
}

/// Corpus error type. Kept to the variants `BomArtifact::from_json` can actually raise on this
/// side (`modelfold::vision::corpus::CorpusError` also has `DuplicateId`/`UnknownReference`/
/// `InvalidNumber`, raised only by the catalog machinery `iotadb` doesn't use — see this module's
/// header — so those three are left out here rather than carried as permanently-unused variants).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CorpusError {
    /// Codec (syntax) failure.
    Codec(String),
    /// Required shape or field failure.
    Shape(String),
    /// Artifact content hash does not match its canonical payload.
    ContentHashMismatch,
}

impl fmt::Display for CorpusError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Codec(message) | Self::Shape(message) => formatter.write_str(message),
            Self::ContentHashMismatch => formatter.write_str("BOM content hash mismatch"),
        }
    }
}

impl std::error::Error for CorpusError {}

/// Lightweight, portable log entry for BOM assembly. A DVC store translates its native log into
/// this; `bom_from_log` turns it into a sealed `BomArtifact`. Kept free of any specific store
/// dependency so any Lorelake-backed or Oxen-backed store can feed it.
#[derive(Clone, Debug, PartialEq)]
pub struct CorpusLogEntry {
    /// Revision content hash.
    pub version_id: String,
    /// Parent revision hash, or `None` for the root.
    pub parent: Option<String>,
    /// Total bytes of the revision.
    pub total_bytes: usize,
    /// Attesting actor, if any.
    pub author: Option<String>,
    /// Attestation message, if any.
    pub message: Option<String>,
    /// Attestation time, Unix epoch nanoseconds, if any.
    pub timestamp_ns: Option<i64>,
}

/// Assembles a dataset `BomArtifact` from a revision log.
///
/// `inputs` is the set of parent revisions the artifact derives from; `code`, `model`,
/// `environment`, `evidence`, and `licenses` are supplied by the caller. The `attestation` trail
/// is derived directly from the log — one `BomAttestation` per entry, oldest first — which is the
/// closure of who changed what and when.
#[allow(clippy::too_many_arguments)] // the log's parts are all caller-supplied, one each
pub fn bom_from_log(
    dataset_id: String,
    revision_id: String,
    created_at_ns: Option<i64>,
    log: &[CorpusLogEntry],
    inputs: Vec<BomInput>,
    code: Vec<BomCode>,
    model: Option<BomModel>,
    environment: Option<BomEnvironment>,
    evidence: Vec<BomEvidence>,
    licenses: Vec<String>,
) -> BomArtifact {
    let attestation: Vec<BomAttestation> = log
        .iter()
        .map(|entry| BomAttestation {
            author: entry.author.clone().unwrap_or_default(),
            timestamp_ns: entry.timestamp_ns.unwrap_or(0),
            message: entry.message.clone().unwrap_or_default(),
            revision_id: entry.version_id.clone(),
        })
        .collect();
    BomArtifact::new(
        dataset_id,
        ArtifactKind::Dataset,
        revision_id,
        created_at_ns,
        inputs,
        code,
        model,
        environment,
        attestation,
        evidence,
        licenses,
    )
}

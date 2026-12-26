//! Generalized schema-driven ontology for Webfold.
//!
//! This is not a research-only ontology. It is a small, typed data model that can
//! represent any schema, instance, extraction, and workflow: research, marketing,
//! GTM, CRM enrichment, prospecting, etc. The same ontology drives the webgui schema
//! preview, the Firecrawl-style extract endpoint, and the Clay-style enrichment workflow.
//!
//! Four merges from `Song.Table` applied to the ontology:
//!   * keep  (NB) — identity of schemas, entities, sources, URLs, deduplication
//!   * set   (B)  — object properties, schema metadata, field definitions
//!   * count (B/U) — confidence scores, citation counts, usage, salience
//!   * link  (loop/4th) — source→entity, entity→entity, workflow steps
//!
//! Every struct derives `wirefold::Term` so the schema can be rendered and parsed
//! across JSON/BAML/CSV/TOON/POML/YAML without per-format code (`state_congr`).
//!
//! This module holds the schema/instance layer and its provenance: §1 schemas, §2 entities
//! and episodes, §4 sources/PII/extractions with the `provenance` graph walk, and the
//! domain schema examples + JSON-Schema bridge that read them. The Foundry catalogue
//! vocabulary sits in the child module beside it.

use serde::{Deserialize, Serialize};

/// The Foundry/Palantir catalogue: §3 object/link/action/value types and the `Ontology`
/// catalogue itself, §5–§7 workflows, relationships and projects, and the tracker ontology
/// built out of them.
///
/// PRIVATE and glob-re-exported. Every item keeps its `crate::…` path, so no
/// caller changes and nothing needed opening — a child reads this module's private items
/// through `use super::*`, which reaches descendants and only descendants.
mod foundry;
pub use foundry::*;

// civic, infra, geopolity, and trust_safety were domain-specific catalogues that lived here
// with zero coupling to anything else in bedrock — moved to the `domain-ontologies` crate
// (github.com/webfold-ai/domain-ontologies) so bedrock isn't the only thing that can depend on
// them. Reach them as `domain_ontologies::{civic, infra, geopolity, trust_safety}::*` now.

/// Scalar-property conflict detection + safe resolution for episode-sourced entities — the gap
/// `provenance::merge_facts`'s doc comment names and defers. See its module doc for the proof
/// this rides (`merge_max_converges`, `proof/Closures/Applied/OntologyClosure.lean`).
mod conflicts;
pub use conflicts::*;

/// Transitive closure over the link graph — schema-level (`LinkType`) and instance-level
/// (`Relationships`). See its module doc for what's ported from `OntologyClosure.lean` vs
/// `Iotadb.lean` and the `rfl`-only caveat on both.
mod reasoning;
pub use reasoning::*;

// Boards, states, pages and blocks — moved to `domain-ontologies` (`domain_ontologies::board`)
// alongside civic/infra/geopolity/trust_safety, for the same reason: a domain client of the
// union machinery below, zero coupling to anything else in bedrock.

/// The store: `OntologyStore`, `put_row`/`load_ontology`, traversal (`TraversalSpec`/`AggFn`),
/// the change-event log (`OntologyEvent`), the universal import path (`lift_ontology`, its own
/// `import` child), and OWL/Turtle both ways (its own `owl` child). Was the sibling directory
/// `ontology_store/` — moved in here so there is one module tree for the ontology, not two.
/// Gated on `native`: it rides `iotadb`.
mod store;
pub use store::*;

/// SQL catalog / graph snapshot -> `Ontology` (`catalog_to_ontology`, `graph_snapshot_to_ontology`)
/// — schema inference from a live source, not hand-authored. Was the top-level `dbx_ontology.rs`.
/// Deliberately ungated: usable without `native`.
pub mod dbx;
pub use dbx::*;

/// Relationships/Tuple -- moved verbatim from bedrock's native_lib.rs (2026-09-21), where it
/// lived unnoticed as the "Iotadb/Authzed face" despite provenance/twin_edge below already
/// depending on it here. Flattened like dbx/foundry: provenance's own code calls it bare
/// (Relationships, not relationships::Relationships).
mod relationships;
pub use relationships::*;

/// The reflective face: object types generated from registered iotadb models
/// (`reflect_object_types`), overlaid onto the static core (`overlay_reflected`), emitted as
/// merged JSON (`emit_merged`) — this is how `UNIVERSAL_ONTOLOGY_REFLECTED.json` stays in sync
/// with the Rust models instead of drifting. Was the top-level `ontology_reflect.rs`. **Use this
/// before hand-writing a new builder function** — a hand-rolled `Ontology` construction (the
/// mistake this whole module was reorganized to stop repeating) is exactly what this exists to
/// replace.
mod reflect;
pub use reflect::*;

/// Namespacing/union helpers (`namespace_sql`, `namespace_graph`, `zero_collision`, `into_store`)
/// for landing multiple independently-built ontologies into one shared `OntologyStore` without id
/// collisions — see `bedrock/examples/unified_dev_domain.rs`. Was the top-level
/// `codebase_memory.rs`.
mod codebase_memory;
pub use codebase_memory::*;
// The security finding record (Orca item 949 slice 2, matrix rows S01/S02): the 0sec findings
// table as a `finding` object type beside the quality `issue`, with the SARIF / scan-JSONL /
// manual lifts and the provenance materialisation its ingest route lands through. Glob
// re-exported like codebase_memory: `FindingRecord` and the loaders are called bare.
mod findings;
pub use findings::*;

// Domain catalogues (civic/board/agent_sessions/geopolity/infra/trust_safety) -- clients of the
// union machinery above, consolidated back in here (2026-09-21) since iotadb's own code already
// referenced crate::ontology::civic_ontology/board_ontology/etc unconditionally; they can't live
// in a separate domain-ontologies crate without iotadb depending back on it, which would be the
// exact cycle the original iotadb/bedrock split was designed to avoid. `twin` stays out --
// already correctly extracted to the standalone `service-twin` crate.
// agent_sessions stays namespaced -- iotadb's own catalogue registration already calls it
// module-qualified (crate::ontology::agent_sessions::agent_sessions_ontology).
pub mod agent_sessions;
// The code-edge producer (source → file/definition/imported_symbol + defines/calls/imports/extends/
// implements). Namespaced: its `extract`/`parse_rust` names would clash if glob-flattened.
pub mod code_edges;
// The other five are called bare (crate::ontology::civic_ontology, not ::civic::civic_ontology)
// by that same pre-existing registration code, so they flatten like dbx/foundry above.
mod board;
pub use board::*;
// Goals, check-ins, spaces, folders, attachments, custom fields and the cross-links that fuse the
// tracker, the board and Operately. Called bare (`crate::ontology::portfolio_ontology`), like board.
mod portfolio;
pub use portfolio::*;
mod civic;
pub use civic::*;
mod geopolity;
pub use geopolity::*;
mod infra;
pub use infra::*;
mod trust_safety;
pub use trust_safety::*;
// STRIPS planning over action specs. Not glob re-exported: `Plan`, `Fact` and
// `Approval` would collide with names re-exported at the crate root.
pub mod plan;
pub mod plan_exec;
pub mod plan_store;

/// The digital-twin projection loop — moved to `domain-ontologies` (`domain_ontologies::twin`),
/// the same as the other domain clients of the union machinery below.

// ═══════════════════════════════════════════════════════════════════════════════
// §1. SCHEMAS — the type layer
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    String,
    Number,
    Boolean,
    Date,
    Url,
    Email,
    Phone,
    Text,
    Enum(Vec<String>),
    /// Nested object. Stores the fields directly; the schema name is the parent field name.
    Object(Vec<SchemaField>),
    /// Array of a single element type. The Vec must contain exactly one FieldType.
    Array(Vec<FieldType>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
#[serde(rename_all = "snake_case")]
pub enum FieldFormat {
    Plain,
    Markdown,
    Html,
    Json,
    /// Currency with a code, e.g. `Currency("USD".into())`.
    Currency(String),
    Percentage,
    Regex(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
#[serde(rename_all = "snake_case")]
pub enum FieldConstraint {
    Required,
    MinLength(usize),
    MaxLength(usize),
    Min(f64),
    Max(f64),
    Pattern(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct SchemaField {
    pub name: String,
    pub description: String,
    pub field_type: FieldType,
    pub format: FieldFormat,
    pub required: bool,
    pub constraints: Vec<FieldConstraint>,
    pub default: Option<PropertyValue>,
}

impl SchemaField {
    pub fn new(name: impl Into<String>, field_type: FieldType) -> Self {
        SchemaField {
            name: name.into(),
            description: String::new(),
            field_type,
            format: FieldFormat::Plain,
            required: false,
            constraints: Vec::new(),
            default: None,
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn required(mut self) -> Self {
        self.required = true;
        self
    }
}

/// A schema is the type contract. It is the Foundry-style persistent ontology face
/// of the same extraction that Firecrawl treats as ephemeral per-request JSON Schema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Schema {
    pub schema_id: String,
    pub name: String,
    pub description: String,
    pub version: String,
    pub fields: Vec<SchemaField>,
    /// Domain tag: `gtm`, `research`, `marketing`, `finance`, `healthcare`, etc.
    pub domain: String,
    pub created_at: String,
}

impl Schema {
    pub fn field_named(&self, name: &str) -> Option<&SchemaField> {
        self.fields.iter().find(|f| f.name == name)
    }

    pub fn required_fields(&self) -> Vec<&SchemaField> {
        self.fields.iter().filter(|f| f.required).collect()
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §2. INSTANCES — entities and property values
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
#[serde(rename_all = "snake_case")]
pub enum PropertyValue {
    String(String),
    Number(f64),
    Boolean(bool),
    Date(String),
    Url(String),
    Email(String),
    Phone(String),
    Text(String),
    Enum(String),
    Object(Vec<Property>),
    Array(Vec<PropertyValue>),
    Null,
}

impl PropertyValue {
    pub fn as_string(&self) -> Option<&str> {
        match self {
            PropertyValue::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[PropertyValue]> {
        match self {
            PropertyValue::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_object_properties(&self) -> Option<&[Property]> {
        match self {
            PropertyValue::Object(p) => Some(p),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, PropertyValue::Null)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Property {
    pub name: String,
    pub value: PropertyValue,
}

impl Property {
    pub fn new(name: impl Into<String>, value: PropertyValue) -> Self {
        Property {
            name: name.into(),
            value,
        }
    }
}

/// An entity is a typed instance of a schema. It is the `set` face of the ontology:
/// properties replace, identity is stable, and provenance is explicit.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Entity {
    pub entity_id: String,
    pub schema_id: String,
    pub source_id: String,
    pub properties: Vec<Property>,
    pub confidence: f64,
    pub extracted_at: String,
}

impl Entity {
    /// Construct an entity with the shared cross-surface identity.
    ///
    /// Adapters keep their source-local identifier in `source_id`; `entity_id` is the
    /// canonical subject used by ontology, planning, runtime, simulation, and billing.
    #[allow(clippy::too_many_arguments)] // the shared cross-surface identity, one argument per part
    pub fn canonical(
        scope: &str,
        kind: &str,
        key: &str,
        schema_id: impl Into<String>,
        source_id: impl Into<String>,
        properties: Vec<Property>,
        confidence: f64,
        extracted_at: impl Into<String>,
    ) -> Option<Self> {
        Some(Self {
            entity_id: canonical_subject_id(scope, kind, key)?,
            schema_id: schema_id.into(),
            source_id: source_id.into(),
            properties,
            confidence,
            extracted_at: extracted_at.into(),
        })
    }

    pub fn property(&self, name: &str) -> Option<&PropertyValue> {
        self.properties
            .iter()
            .find(|p| p.name == name)
            .map(|p| &p.value)
    }
}

/// Build the stable subject identity shared by ontology, planning, runtime,
/// simulation, and billing projections.
///
/// This is deliberately a string contract over the existing `Entity` shape,
/// not a second identity type. Each component is one path segment so the
/// resulting value is unambiguous and safe to use as a IotaDB/ontology key.
/// Source-specific ids remain aliases and must not replace this value.
#[must_use]
pub fn canonical_subject_id(scope: &str, kind: &str, key: &str) -> Option<String> {
    let parts = [scope, kind, key];
    if parts.iter().any(|part| {
        let trimmed = part.trim();
        trimmed.is_empty()
            || trimmed != *part
            || trimmed.contains('/')
            || trimmed.contains('\n')
            || trimmed.contains('\r')
            || part.chars().any(char::is_control)
    }) {
        return None;
    }
    Some(parts.join("/"))
}

/// Encode a source key into one deterministic identity segment.
///
/// Paths and symbols legitimately contain `/` and `%`; callers must normalize those values
/// before passing them to [`canonical_subject_id`]. Percent-encoding every non-safe byte keeps
/// the operation reversible without permitting a source value to create a second identity path.
#[must_use]
pub fn canonical_key(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.trim() != raw || raw.chars().any(char::is_control) {
        return None;
    }
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b':') {
            encoded.push(byte as char);
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }
    Some(encoded)
}

/// The canonical relation vocabulary used by projections. A digital twin is the existing
/// [`Entity`] plus its [`Relationship`] rows: state, observation, desired, and simulation values
/// remain ordinary [`Property`] values or typed edges. These constants prevent adapters from
/// silently inventing spelling variants for the same edge; they do not introduce a twin type.
pub mod twin_edge {
    pub const SAME_AS: &str = "same_as";
    pub const ALIAS_OF: &str = "alias_of";
    pub const DUPLICATE_OF: &str = "duplicate_of";
    pub const SUPERSEDED_BY: &str = "superseded_by";
    pub const CONTAINS: &str = "contains";
    pub const PART_OF: &str = "part_of";
    pub const COMPOSED_OF: &str = "composed_of";
    pub const LOCATED_IN: &str = "located_in";
    pub const OPERATES: &str = "operates";
    pub const DEPENDS_ON: &str = "depends_on";
    pub const SERVES: &str = "serves";
    pub const DEPLOYED_ON: &str = "deployed_on";
    pub const CONNECTED_TO: &str = "connected_to";
    pub const OBSERVED_BY: &str = "observed_by";
    pub const DERIVED_FROM: &str = "derived_from";
    pub const INDEXED_BY: &str = "indexed_by";
    pub const SUPPORTS: &str = "supports";
    pub const CONTRADICTS: &str = "contradicts";
    pub const TARGETS: &str = "targets";
    pub const DECOMPOSES_TO: &str = "decomposes_to";
    pub const BLOCKED_BY: &str = "blocked_by";
    pub const PRODUCES: &str = "produces";
    pub const REPLAYS: &str = "replays";
    pub const INVOKES: &str = "invokes";
    pub const RUNS_AS: &str = "runs_as";
    pub const AUTHORIZES: &str = "authorizes";
    pub const APPROVES: &str = "approves";
    pub const COMPENSATES: &str = "compensates";
    pub const MIRRORS: &str = "mirrors";
    pub const PARAMETERIZES: &str = "parameterizes";
    pub const CONSTRAINS: &str = "constrains";
    pub const PREDICTS: &str = "predicts";
    pub const DIVERGES_FROM: &str = "diverges_from";
    pub const MEMBER_OF: &str = "member_of";
    pub const GOVERNED_BY: &str = "governed_by";
    pub const INFLUENCES: &str = "influences";
    pub const TRUSTS: &str = "trusts";
    pub const COORDINATES_WITH: &str = "coordinates_with";
    pub const OWNED_BY: &str = "owned_by";
    pub const SUBSCRIBED_TO: &str = "subscribed_to";
    pub const METERED_BY: &str = "metered_by";
    pub const HAS_ISSUE: &str = "has_issue";
    pub const HAS_METRIC: &str = "has_metric";
    pub const MEASURES: &str = "measures";
    pub const DEFINES: &str = "defines";
    pub const CALLS: &str = "calls";
    pub const BILLED_TO: &str = "billed_to";
    pub const AUTHORIZED_FOR: &str = "authorized_for";
    pub const SCOPED_TO: &str = "scoped_to";
    pub const DELEGATED_TO: &str = "delegated_to";
    pub const REVOKED_BY: &str = "revoked_by";
}

/// An episode — the raw source as ingested, the ground-truth stream every derived fact
/// traces back to (the Graphiti provenance model).
///
/// Unlike `Entity.source_id: String` — a single origin that cannot hold many sources —
/// an entity is *supported by* many episodes via the store's edge face. Each episode
/// carries its own `verified` flag; the policy gate blocks any entity whose supporting
/// episodes are not all verified.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Episode {
    pub episode_id: String,
    /// The origin of the raw data (path, thread, transcript, doc).
    pub source_id: String,
    /// The raw content as ingested.
    pub content: String,
    pub ingested_at: String,
    /// Whether the source has been verified. The policy gate blocks any entity whose
    /// supporting episodes are not all verified.
    pub verified: bool,
    /// Tags for the tag projection.
    pub tags: Vec<String>,
}

impl Episode {
    pub fn new(episode_id: impl Into<String>, source_id: impl Into<String>) -> Self {
        Episode {
            episode_id: episode_id.into(),
            source_id: source_id.into(),
            content: String::new(),
            ingested_at: String::new(),
            verified: false,
            tags: Vec::new(),
        }
    }

    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = content.into();
        self
    }

    pub fn verified(mut self, verified: bool) -> Self {
        self.verified = verified;
        self
    }

    pub fn tagged(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §4. PROVENANCE — sources, PII, and extractions
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
#[serde(rename_all = "snake_case")]
pub enum SourceType {
    Web,
    Arxiv,
    YouTube,
    Bookmark,
    Collection,
    Api,
    File,
    Crm,
    Warehouse,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct PiiFinding {
    pub entity_type: String,
    pub start: usize,
    pub end: usize,
    pub score: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct DataSource {
    pub source_id: String,
    pub source_type: SourceType,
    pub url: Option<String>,
    pub title: Option<String>,
    pub accessed_at: String,
    pub raw_text: String,
    pub redacted_text: String,
    pub pii_findings: Vec<PiiFinding>,
}

/// Result of applying a schema to a source. One extraction = one root entity.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, wirefold::Term)]
pub struct Extraction {
    pub extraction_id: String,
    pub schema_id: String,
    pub source_id: String,
    pub root_entity: Entity,
    pub confidence: f64,
    pub pii_findings: Vec<PiiFinding>,
    pub extracted_at: String,
}

// ── provenance as a relationship graph ──────────────────────────────────
//
// [`Entity::source_id`] holds ONE source. That is the shape Graffiti's opening failure mode is
// about: a fact supported by an electronic health record *and* a patient-typed intake chat
// cannot be written down, so it gets presented as a clean confident fact and misleads whoever
// reads it. Entity resolution has the same defect — merging two identities can only keep one
// side's source, silently dropping lineage.
//
// The fix is not a new store. `subject#relation@object` already models this, and
// `bedrock::Relationships` is that store with the temporal window and the enumeration face it
// needs. Provenance is three relation names over it:
//
// ```text
// episode:intake-chat  source_of      fact:penicillin-allergy
// episode:intake-chat  tagged         tag:unconfirmed
// fact:penicillin-allergy  superseded_by  fact:no-penicillin-allergy
// ```
//
// Written as tuples it rides every masquerade face — the graph engines
// ([`crate::GraphKind`]), the RESP/Postgres/ClickHouse projections, and the same
// `Relationships` an opsfold process already holds — instead of being a structure only this
// module knows how to read.
//
// `source_id` stays as it is. Nothing that reads it breaks; what it cannot express now has a
// place to live.

// [`Episode`] above already models the source node, and already says why `source_id` is not
// enough. What was missing is the *walk* — the relation names and the operations over them, so
// "which episodes support this fact" is a question the store can answer rather than a comment.
//
// `Episode::verified` and `Episode::tags` stay the ingestion-time record of what a source is;
// [`provenance::tag`] projects them into the graph so a *fact* can be asked the same question.

/// An episode supports a fact. The walk's edge.
pub const SOURCE_OF: &str = "source_of";
/// An episode carries a classification. Projection follows this to reach a fact's tags.
pub const TAGGED: &str = "tagged";
/// A fact was corrected by a later one. The correction edge, pointing FORWARD in time:
/// subject = the fact that was replaced, object = the fact that replaced it.
///
/// agentic-memory (`github.com/agentralabs/agentic-memory`, Fact/Decision/Inference/Correction
/// nodes joined by `caused_by`/`supports`/`contradicts`/`supersedes`/`related_to`/`part_of`/
/// `temporal_next`) names this edge `supersedes` and points it backwards — from the `Correction`
/// node to what it corrects — because its walk starts at the correction. Ours starts at the id a
/// caller already holds, which is the OLD one, and walks forward to what stands now
/// (`provenance::resolve`). Storing it old→new is what makes that walk `reasoning::reachable`
/// unchanged rather than a second copy of the same traversal differing only in which end of the
/// edge it reads — a code path where a parameter would do. The edge has two ends either way:
/// `rel.expand(SUPERSEDED_BY, new)` reads it in agentic-memory's direction, and
/// `rel.tuple(old, SUPERSEDED_BY, new).context` is the reason the correction was made.
///
/// The other six edge names need no code at all. A relation name is a `&str` argument to the same
/// `Relationships` store, so `contradicts` or `temporal_next` is a datum, not a mechanism — the
/// same reason the four node *types* are not an enum here (see `provenance::resolve`'s closing
/// note).
pub const SUPERSEDED_BY: &str = "superseded_by";
/// A fact and its negation both stand, unresolved — the paraconsistent case: neither
/// [`Relationships`] nor anything reading it infers new facts automatically from old ones, so a
/// fact tagged (via [`provenance::tag`]) as `"disproven"` alongside one still positively sourced
/// does not explode into triviality the way a classical inference engine would. No code beyond
/// this constant is needed, for the same reason `SUPERSEDED_BY`'s own doc gives: a relation name
/// is a datum, not a mechanism.
pub const CONTRADICTS: &str = "contradicts";

/// A rule an agent applies before acting on a fact.
///
/// Three faces, and each is a rule from real practice: require every source to be consented,
/// require at least one to be clinical, refuse if any is unconfirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Policy {
    /// Every supporting episode carries the tag. The consent rule.
    EveryEpisode(String),
    /// At least one does. "A verified source exists."
    AnyEpisode(String),
    /// None does. The safety rule: block if even one source is unconfirmed.
    NoEpisode(String),
}

/// What `provenance::resolve` found at the end of a [`SUPERSEDED_BY`] chain.
///
/// Not `Option<String>`. A fork (two corrections landing on the same fact from two replicas) and
/// a supersede cycle are both real states of an append-only log that no replica can rule out
/// locally, and collapsing either into "no answer" — or into one arbitrarily chosen winner — is
/// exactly the silent loss this layer exists to prevent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// The reached facts nothing supersedes: current truth. One entry is the ordinary case, and
    /// it is the queried fact itself when nothing ever corrected it. Two or more means the chain
    /// forked — deconfliction is [`resolve_by_max`]'s job, not this walk's, since picking a
    /// winner by traversal order is the bare last-write-wins `merge_B_order_matters` disproves.
    ///
    /// Sorted, and never empty.
    Facts(Vec<String>),
    /// Every fact the walk reached is superseded by another fact the walk reached — only
    /// possible if the chain closed into a cycle. Carries the whole walk, the queried fact
    /// included, sorted. Returned rather than an empty `Facts` so a caller cannot read "nothing
    /// stands" as "resolved to nothing"; see `provenance::resolve` for why a cycle is answered
    /// instead of assumed away.
    Cycle(Vec<String>),
}

impl Standing {
    /// The single standing fact, or `None` when the chain forked or cycled — the ergonomic read
    /// for the ordinary case that does not hide the two cases that are not ordinary.
    pub fn one(&self) -> Option<&str> {
        match self {
            Standing::Facts(facts) if facts.len() == 1 => Some(facts[0].as_str()),
            _ => None,
        }
    }
}

/// The operations, over the relationship store.
///
/// Free functions rather than a wrapper type: the store is the state, and a struct owning a
/// borrow of it would only make callers fight the borrow checker for no added meaning.
pub mod provenance {
    use super::{Policy, Standing, SOURCE_OF, SUPERSEDED_BY, TAGGED};
    use crate::Relationships;
    use std::collections::BTreeSet;

    /// Record that an episode supports a fact, with the reason it was extracted.
    pub fn support(
        rel: &mut Relationships,
        episode: &str,
        fact: &str,
        at: i64,
        why: impl Into<String>,
    ) {
        rel.relate_with(episode, SOURCE_OF, fact, at, why);
    }

    /// [`support`], carrying how much to trust this episode's claim — see
    /// [`Relationships::relate_weighted`].
    pub fn support_weighted(
        rel: &mut Relationships,
        episode: &str,
        fact: &str,
        at: i64,
        why: impl Into<String>,
        weight: f64,
    ) {
        rel.relate_weighted(episode, SOURCE_OF, fact, at, why, weight);
    }

    /// Classify an episode. Facts inherit this through [`tags_of`] rather than storing a copy.
    pub fn tag(rel: &mut Relationships, episode: &str, tag: &str) {
        rel.relate(episode, TAGGED, tag);
    }

    /// The graph walk: every episode currently supporting `fact`.
    pub fn sources_of<'a>(rel: &'a Relationships, fact: &str) -> Vec<&'a str> {
        rel.expand(SOURCE_OF, fact)
    }

    /// The walk as of a moment — what supported this fact *then*.
    pub fn sources_at<'a>(rel: &'a Relationships, fact: &str, when: i64) -> Vec<&'a str> {
        rel.expand_at(SOURCE_OF, fact, when)
    }

    /// Every episode currently supporting `fact`, paired with the trust weight it was recorded
    /// with ([`Relationships::relate_weighted`], defaulting to `1.0`). The tracked structure a
    /// confidence read is computed *over* — never re-derive the source set, read it once here.
    pub fn source_weights(rel: &Relationships, fact: &str) -> Vec<(String, f64)> {
        sources_of(rel, fact)
            .into_iter()
            .map(|episode| {
                let w = rel
                    .tuple(episode, SOURCE_OF, fact)
                    .map(|t| t.weight)
                    .unwrap_or(1.0);
                (episode.to_string(), w)
            })
            .collect()
    }

    /// Independent-evidence confidence: `1 - Π(1 - wᵢ)`. Two weak-but-independent sources combine
    /// into a stronger claim than either alone — the semiring-homomorphism read for "how much do
    /// these sources, taken together, support this."
    #[must_use]
    pub fn confidence_noisy_or(weights: &[(String, f64)]) -> f64 {
        1.0 - weights
            .iter()
            .fold(1.0, |acc, (_, w)| acc * (1.0 - w.clamp(0.0, 1.0)))
    }

    /// Best-single-source confidence — the Viterbi-style read, and the same max-CRDT shape
    /// [`super::conflicts::resolve_by_max`] already uses: order-independent, never lower than any
    /// individual source's own weight.
    #[must_use]
    pub fn confidence_max(weights: &[(String, f64)]) -> f64 {
        weights.iter().map(|(_, w)| *w).fold(0.0_f64, f64::max)
    }

    // Truth decay / half-life: zero surviving literature citations and no caller specifying what
    // decays or at what rate — not built. The hook, if one ever appears, is a read-time transform
    // of `weight` before it reaches `confidence_noisy_or`/`confidence_max`, not new storage:
    //   decayed_weight(weight, age, half_life) = weight * 0.5f64.powf(age / half_life)
    // `age` and `half_life` would come from the caller (e.g. `sources_at`'s `when` minus each
    // tuple's `valid_from`) — this module has no wall clock and shouldn't grow one for this alone.

    /// Metadata projection: the union of every supporting episode's tags.
    ///
    /// Derived, never stored. A tag copied onto the fact would be a second truth that drifts the
    /// moment a source is added, removed, or superseded.
    pub fn tags_of(rel: &Relationships, fact: &str) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for episode in sources_of(rel, fact) {
            for t in rel.objects_of(episode, TAGGED) {
                out.insert(t.to_string());
            }
        }
        out
    }

    /// Whether a fact satisfies a policy.
    ///
    /// A fact with no sources fails `EveryEpisode` and `AnyEpisode` and passes `NoEpisode`. That
    /// is deliberate: "every source is consented" is not satisfied by having no sources, and a
    /// safety rule should not fire on a fact nothing supports — it should fail the *existence*
    /// check first, which is [`sources_of`] returning empty.
    pub fn satisfies(rel: &Relationships, fact: &str, policy: &Policy) -> bool {
        let episodes = sources_of(rel, fact);
        match policy {
            Policy::EveryEpisode(t) => {
                !episodes.is_empty() && episodes.iter().all(|e| rel.check(e, TAGGED, t))
            }
            Policy::AnyEpisode(t) => episodes.iter().any(|e| rel.check(e, TAGGED, t)),
            Policy::NoEpisode(t) => !episodes.iter().any(|e| rel.check(e, TAGGED, t)),
        }
    }

    /// Retire a fact: every support stops holding as of `at`.
    ///
    /// The edges stay readable through [`sources_at`], so the record of what was believed, and
    /// on what basis, survives being wrong.
    pub fn invalidate(rel: &mut Relationships, fact: &str, at: i64) -> usize {
        let episodes: Vec<String> = sources_of(rel, fact)
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut n = 0;
        for e in episodes {
            if rel.invalidate(&e, SOURCE_OF, fact, at) {
                n += 1;
            }
        }
        n
    }

    /// Deconfliction: new data contradicts an old fact.
    ///
    /// Three appends, no rewrite. The old fact's supports are closed at `at`, the new fact's
    /// support opens there, and a [`SUPERSEDED_BY`] edge records that the second replaced the
    /// first — so a walk at any earlier time still returns the old answer with the episodes that
    /// justified it ([`sources_at`]), and a walk from the old id now reaches the new one
    /// ([`resolve`]). This is the operation that keeps an agent off stale context without erasing
    /// how it got there.
    ///
    /// **Why that edge is navigation, not preservation.** agentic-memory needs its `supersedes`
    /// edge to keep history at all: its store is mutable, so without the edge a correction
    /// overwrites the fact and what was believed is gone. Ours cannot overwrite.
    /// [`Relationships`] only appends; [`invalidate`] closes a validity window
    /// (`Tuple::invalid_at`) instead of deleting a row, and `rel.tuples()` is the audit face over
    /// every tuple ever written, retracted ones included. History is therefore already kept
    /// before this function is called, and the edge buys only the *route* between two facts —
    /// which makes [`resolve`] a read over data the journal holds anyway rather than a feature
    /// bolted onto a mutable store. Contract §5's discipline, the same one the version store
    /// applies to content-addressed objects: nothing is destroyed, so "what did we believe then"
    /// stays a query.
    ///
    /// The reason travels onto both edges: `why` is the new support's context AND the correction
    /// edge's, because "what replaced this, and why" is one question.
    pub fn supersede(
        rel: &mut Relationships,
        old_fact: &str,
        new_fact: &str,
        by_episode: &str,
        at: i64,
        why: impl Into<String>,
    ) {
        let why = why.into();
        invalidate(rel, old_fact, at);
        support(rel, by_episode, new_fact, at, why.clone());
        rel.relate_with(old_fact, SUPERSEDED_BY, new_fact, at, why);
    }

    /// Walk the supersede chain from `fact` to what stands now.
    ///
    /// **Not a new traversal.** `proof/Runtime/Iotadb.lean`'s `reach` is *the transitive collapse*
    /// — the one-hop fold iterated to its least fixpoint — and that file is explicit that
    /// SpiceDB/Zanzibar `check` is that collapse rather than a separate engine. `super::reachable`
    /// already ports `reach` over a [`Relationships`] graph (one relation name, an `objects_of`
    /// hop, a seen-set that turns the frontier into a fixpoint). So resolution is that function
    /// under the [`SUPERSEDED_BY`] relation plus one predicate: of everything the walk reached,
    /// keep the ids nothing supersedes. A correction chain is a reachability query whose relation
    /// name happens to be `superseded_by` — the NB/SELECT face applied to the collapse's output,
    /// not a fourth mechanism.
    ///
    /// **Order-free (contract §3).** The walk visits in whatever order the tuples were appended —
    /// `objects_of` scans the store's insertion-ordered tuple list — so the *answer* is sorted
    /// before it is returned. Two replicas fed the same corrections in different orders resolve
    /// identically, which is the `merge_BU_converges` property [`merge_facts`] cites, here over
    /// the reachable set instead of the source set.
    ///
    /// **Cycles.** `a` superseded by `b` superseded by `a` is writable in an append-only log two
    /// replicas fed independently, so it has to be answered, not assumed away. The seen-set inside
    /// `reachable` terminates the walk — that is what makes it a least fixpoint rather than a loop
    /// — and what remains is that no reached id is un-superseded. The honest answer to "what
    /// stands" is then *nothing does*, returned as [`Standing::Cycle`] carrying the members, never
    /// as an empty `Facts` a caller could mistake for a resolved answer. A fork where one branch
    /// cycles and another terminates returns the branch that terminates: a cycle contributes no
    /// standing fact, and is only reported when no branch stands at all.
    ///
    /// Reads only, and `fact` itself is the answer when nothing supersedes it — including for an
    /// id this store has never seen. Absence of a correction is not absence of the fact; whether
    /// the fact is supported at all is [`sources_of`]'s question, asked separately and on purpose.
    ///
    /// **On agentic-memory's four node types.** Fact/Decision/Inference/Correction are not added
    /// as an enum, because they are already representable: a node is a string id in the same
    /// store, and its class is an edge — [`tag`] writes exactly that, [`tags_of`] projects it, and
    /// [`satisfies`] gates on it (`Policy::AnyEpisode("correction")`). Making the class a Rust
    /// type would move a datum into the mechanism and force every new node kind through a
    /// recompile, which is the trade contract §2 names: the only per-role freedom is the
    /// applicative, and here the role is a relation name and a tag, both already parameters.
    pub fn resolve(rel: &Relationships, fact: &str) -> Standing {
        let mut walk = super::reachable(rel, SUPERSEDED_BY, fact);
        walk.push(fact.to_string());
        let mut standing: Vec<String> = walk
            .iter()
            .filter(|f| rel.objects_of(f.as_str(), SUPERSEDED_BY).is_empty())
            .cloned()
            .collect();
        if standing.is_empty() {
            walk.sort();
            return Standing::Cycle(walk);
        }
        standing.sort();
        Standing::Facts(standing)
    }

    /// [`resolve`], scored — the deconfliction [`Standing::Facts`]'s own doc defers to
    /// [`super::conflicts::resolve_by_max`], but that function's `Conflict` shape (competing
    /// `PropertyValue`s on one entity/property) doesn't fit a `Standing` fork (competing fact
    /// *ids*), so this is the actual bridge. Every standing fact is scored by
    /// [`confidence_noisy_or`] over its own [`source_weights`], sorted descending — **every
    /// branch is still returned**, nothing is dropped, matching `Standing::Facts`'s own contract
    /// that a fork is a real state to report, not a decision to make silently.
    #[must_use]
    pub fn resolve_weighted(rel: &Relationships, fact: &str) -> Vec<(String, f64)> {
        let facts = match resolve(rel, fact) {
            Standing::Facts(fs) => fs,
            Standing::Cycle(fs) => fs,
        };
        let mut scored: Vec<(String, f64)> = facts
            .into_iter()
            .map(|f| {
                let score = confidence_noisy_or(&source_weights(rel, &f));
                (f, score)
            })
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        scored
    }

    /// Entity resolution: `from` and `into` are the same thing.
    ///
    /// `into` inherits **every** edge `from` currently carries — the [`SOURCE_OF`] source links
    /// that are its lineage, and the [`SUPERSEDED_BY`] links that are its position in a correction
    /// chain, at both ends. Dropping one side's lineage is exactly the silent loss this layer
    /// exists to prevent, and an orphaned correction chain is that same loss one relation over.
    /// Returns how many edges were newly written: support edges **plus** correction edges, so a
    /// merge over a fact that sits on a chain returns more than the episode count it used to.
    ///
    /// **Why the correction edge has to travel, and in both directions.** `from` can sit anywhere
    /// on a chain, and each position loses something different if the edge is left behind:
    ///
    /// * `from` is the OLD end (`from -> newer`): without the forward copy, [`resolve`] on the
    ///   *survivor* answers `into` — a fact that was in fact corrected. That is the bug this
    ///   inheritance fixes and it is worse than an omission: entity resolution hands an agent
    ///   stale context through the very id it was told to use from then on. `into` also has no
    ///   supporting episodes to warn with, because [`supersede`] closed them on `from`.
    /// * `from` is the NEW end (`older -> from`): without the reverse copy, a walk that starts at
    ///   `older` never reaches the survivor. It still terminates on `from`, which is not wrong —
    ///   the two ids name one fact — so [`resolve`] from `older` answers both. That fork is the
    ///   honest shape (nothing in the store says the two ids are one node, and writing
    ///   `from -> into` to say so would be a lie: a merge is not a correction, and it would close
    ///   a 2-cycle whenever `into -> from` already holds).
    /// * `from` is in the MIDDLE: both copies, and they compose — `older -> into -> newer` is the
    ///   whole chain re-rooted on the survivor.
    ///
    /// **Never a self-edge.** Substituting `into` for `from` turns `from -> into` (the survivor is
    /// the correction) and `into -> from` (the survivor is what was corrected) into
    /// `into -> into`. A fact superseding itself is not a state, it is noise — [`resolve`] would
    /// read it as a cycle and report that nothing stands. One predicate drops both:
    /// `subject != object` on the rewritten edge. It reads nothing but the edge itself, so it
    /// cannot depend on what else the store holds or on when the merge ran.
    ///
    /// **Still a set union, still conflict-free (contract §3).** What gets written is
    /// `{ (s,r,o)[from := into] : (s,r,o) holds and has `from` at one end }` minus the self-edges
    /// — a function of the store's edge set alone. No edge is dropped, none is picked as "the
    /// winner", and the result does not depend on the order those edges were appended: that is
    /// `merge_BU_converges` (`proof/Closures/Applied/OntologyClosure.lean`, `origin/main`,
    /// `a314479`, 2026-08-07 — the docstring there names this exact provenance-stamp use case),
    /// now over two relation names instead of one, which is the same union because the rewrite is
    /// per-edge and the relation name rides along untouched. An edge that already holds on `into`
    /// is left exactly as it is rather than rewritten with `from`'s window and reason — **first
    /// value seeds**, never bare last-write-wins — which is what makes a replayed merge write
    /// nothing and keeps two replicas from disagreeing about a shared edge's `context` because
    /// they ran the same merges in a different order.
    ///
    /// **Which merges commute, and which have never commuted.** Two merges commute when neither
    /// one's survivor is the other's merged-away id, and that is the case entity resolution
    /// actually produces. They do NOT commute when they chain — `merge_facts(rel, a, b)` then
    /// `merge_facts(rel, c, a)` — because the second reads the edges `a` holds *when it runs*, and
    /// nothing in the store says `b` is also `a`; run the other way, `c` never sees `b`'s lineage.
    /// That is unchanged here and predates the correction edge: the [`SOURCE_OF`] half has always
    /// had it. The fix is to merge every member of a duplicate group into the one canonical id
    /// rather than into each other (what `bedrock/examples/entity_resolution.rs` does, group by
    /// group), not to give this function a second mechanism for transitive identity.
    ///
    /// What `OntologyClosure.lean` also proves, and this function still does not do:
    /// `merge_B_order_matters` shows naive last-write-wins on a *scalar* field is NOT
    /// conflict-free — a concrete counterexample, not a hand-wave. A future scalar-property
    /// conflict resolver needs `merge_max_converges` (max over any `LinearOrder`) or an equivalent
    /// CRDT, never bare LWW.
    ///
    /// **The one shape this cannot make nice.** If `from` reaches `into` through *two or more*
    /// corrections (`from -> mid -> into`), the substitution yields `into -> mid -> into` and
    /// [`resolve`] reports [`Standing::Cycle`] on the survivor. That is not a state this function
    /// invented — it is the quotient graph the caller asked for, which says the fact was corrected
    /// into `mid` and `mid` corrected back into it. The merge and the chain contradict each other,
    /// and `Standing::Cycle` exists precisely so a contradiction is answered rather than guessed.
    /// Suppressing it would need "does this edge close a loop back to `into`" — a reachability
    /// read over the *current* store, which contains whatever earlier merges wrote, so two
    /// replicas given the same merges in different orders would keep different edges. That trades
    /// §3 away for cosmetics, so it is not done; the one-hop version of the same contradiction is
    /// the self-edge above and is dropped, because a self-edge carries no information either way.
    pub fn merge_facts(rel: &mut Relationships, into: &str, from: &str) -> usize {
        // Read first, write second — the writes below need `&mut rel`. Three roles, one shape:
        // `from` at one end of an edge that holds now, the other end and the relation untouched.
        let touching: Vec<(String, &'static str, String)> = rel
            .expand(SOURCE_OF, from)
            .into_iter()
            .map(|episode| (episode.to_string(), SOURCE_OF, from.to_string()))
            .chain(
                rel.objects_of(from, SUPERSEDED_BY)
                    .into_iter()
                    .map(|newer| (from.to_string(), SUPERSEDED_BY, newer.to_string())),
            )
            .chain(
                rel.expand(SUPERSEDED_BY, from)
                    .into_iter()
                    .map(|older| (older.to_string(), SUPERSEDED_BY, from.to_string())),
            )
            .collect();

        // The rewrite `[from := into]`, carrying each edge's window and reason across, then the
        // two filters: no self-edge, and no clobbering an edge `into` already holds.
        let inherited: Vec<(String, &'static str, String, i64, String)> = touching
            .iter()
            .map(|(subject, relation, object)| {
                let t = rel.tuple(subject, relation, object);
                let at = t.map(|t| t.valid_from).unwrap_or(0);
                let why = t.map(|t| t.context.clone()).unwrap_or_default();
                let rewrite =
                    |end: &String| if end == from { into } else { end.as_str() }.to_string();
                (rewrite(subject), *relation, rewrite(object), at, why)
            })
            .filter(|(subject, relation, object, _, _)| {
                subject != object
                    && !rel
                        .tuple(subject, relation, object)
                        .is_some_and(|t| t.holds_now())
            })
            .collect();

        let n = inherited.len();
        for (subject, relation, object, at, why) in inherited {
            rel.relate_with(&subject, relation, &object, at, why);
        }
        n
    }

    /// Right to be forgotten: erase an episode and everything it alone supported.
    ///
    /// A fact survives iff another episode still supports it. Returns the facts that did not.
    pub fn forget_episode(rel: &mut Relationships, episode: &str) -> Vec<String> {
        let supported: Vec<String> = rel
            .objects_of(episode, SOURCE_OF)
            .iter()
            .map(|s| s.to_string())
            .collect();
        rel.forget(episode);
        supported
            .into_iter()
            .filter(|f| sources_of(rel, f).is_empty())
            .collect()
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §8. DOMAIN SCHEMA EXAMPLES — research, GTM, marketing
// ═══════════════════════════════════════════════════════════════════════════════

/// Firecrawl/Clay-style prospects schema shown in the webgui preview.
/// `prospects: [ { company_name, contact_name, contact_linkedin_url } ]`
pub fn prospects_schema() -> Schema {
    let contact_fields = vec![
        SchemaField::new("company_name", FieldType::String)
            .with_description("Name of the company")
            .required(),
        SchemaField::new("contact_name", FieldType::String)
            .with_description("Full name of the contact")
            .required(),
        SchemaField::new("contact_linkedin_url", FieldType::Url)
            .with_description("LinkedIn profile URL of the contact"),
        SchemaField::new("contact_title", FieldType::String)
            .with_description("Job title of the contact"),
    ];

    Schema {
        schema_id: "prospects".into(),
        name: "Prospects".into(),
        description: "Qualified prospects extracted from a website".into(),
        version: "1".into(),
        domain: "gtm".into(),
        created_at: String::new(),
        fields: vec![SchemaField::new(
            "prospects",
            FieldType::Array(vec![FieldType::Object(contact_fields)]),
        )
        .with_description("List of qualified prospects")
        .required()],
    }
}

/// Clay-style company enrichment schema.
pub fn company_schema() -> Schema {
    Schema {
        schema_id: "company".into(),
        name: "Company".into(),
        description: "A company with firmographic and technographic data".into(),
        version: "1".into(),
        domain: "gtm".into(),
        created_at: String::new(),
        fields: vec![
            SchemaField::new("company_name", FieldType::String)
                .with_description("Legal or brand name")
                .required(),
            SchemaField::new("website", FieldType::Url).with_description("Primary company website"),
            SchemaField::new("linkedin_url", FieldType::Url)
                .with_description("Company LinkedIn page"),
            SchemaField::new("industry", FieldType::String).with_description("Industry category"),
            SchemaField::new("employee_count", FieldType::Number)
                .with_description("Estimated number of employees"),
            SchemaField::new("headquarters", FieldType::String)
                .with_description("City, state, country of headquarters"),
            SchemaField::new("technologies", FieldType::Array(vec![FieldType::String]))
                .with_description("Detected technologies / stack"),
        ],
    }
}

/// Research report schema for the deep-research agent.
pub fn research_report_schema() -> Schema {
    Schema {
        schema_id: "research_report".into(),
        name: "ResearchReport".into(),
        description: "Cited answer report from a research session".into(),
        version: "1".into(),
        domain: "research".into(),
        created_at: String::new(),
        fields: vec![
            SchemaField::new("title", FieldType::String)
                .with_description("Report title")
                .required(),
            SchemaField::new("sections", FieldType::Array(vec![FieldType::Text]))
                .with_description("Markdown sections")
                .required(),
            SchemaField::new("citations", FieldType::Array(vec![FieldType::Url]))
                .with_description("Source URLs"),
            SchemaField::new("confidence", FieldType::Number)
                .with_description("Overall confidence score"),
        ],
    }
}

/// Clay-style enrichment workflow: website → company → prospects → CRM-ready list.
/// Mirrors a Palantir Ontology action chain: extract, link, score, export.
pub fn gtm_enrichment_workflow() -> Workflow {
    Workflow {
        workflow_id: "gtm_enrichment".into(),
        name: "GTM enrichment".into(),
        description: "Extract company firmographics from a website, then find LinkedIn prospects and score them for CRM export.".into(),
        output_schema_id: "prospects".into(),
        created_at: String::new(),
        steps: vec![
            WorkflowStep {
                step_id: "scrape".into(),
                kind: StepKind::Scrape,
                name: "Scrape website".into(),
                input_schema_id: None,
                output_schema_id: Some("company".into()),
                source_urls: vec!["${input.url}".into()],
                config: vec![
                    Property::new("selector", PropertyValue::Text("company page".into())),
                ],
            },
            WorkflowStep {
                step_id: "extract_company".into(),
                kind: StepKind::Extract,
                name: "Extract company".into(),
                input_schema_id: Some("company".into()),
                output_schema_id: Some("company".into()),
                source_urls: vec![],
                config: vec![],
            },
            WorkflowStep {
                step_id: "find_contacts".into(),
                kind: StepKind::Search,
                name: "Find contacts".into(),
                input_schema_id: Some("company".into()),
                output_schema_id: Some("prospects".into()),
                source_urls: vec!["${company.linkedin_url}/about" .into()],
                config: vec![
                    Property::new("query", PropertyValue::String("site:linkedin.com/in/".into())),
                ],
            },
            WorkflowStep {
                step_id: "score".into(),
                kind: StepKind::Score,
                name: "Score prospects".into(),
                input_schema_id: Some("prospects".into()),
                output_schema_id: Some("prospects".into()),
                source_urls: vec![],
                config: vec![
                    Property::new("model", PropertyValue::String("countlm".into())),
                    Property::new("threshold", PropertyValue::Number(0.6)),
                ],
            },
            WorkflowStep {
                step_id: "export_crm".into(),
                kind: StepKind::Export,
                name: "Export to CRM".into(),
                input_schema_id: Some("prospects".into()),
                output_schema_id: Some("prospects".into()),
                source_urls: vec![],
                config: vec![
                    Property::new("destination", PropertyValue::String("crm".into())),
                ],
            },
        ],
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §9. JSON SCHEMA BRIDGE — Firecrawl-compatible schema generation
// ═══════════════════════════════════════════════════════════════════════════════

/// Convert the ontology `Schema` to a JSON Schema (draft-07) string.
/// This is the wire format the webgui preview renders and the extract endpoint accepts.
pub fn to_json_schema(schema: &Schema) -> String {
    let properties = schema
        .fields
        .iter()
        .map(|f| format!("    \"{}\": {}", f.name, json_schema_field(f)))
        .collect::<Vec<_>>()
        .join(",\n");

    let required = schema
        .fields
        .iter()
        .filter(|f| f.required)
        .map(|f| format!("    \"{}\"", f.name))
        .collect::<Vec<_>>()
        .join(",\n");

    format!(
        "{{\n  \"$schema\": \"http://json-schema.org/draft-07/schema#\",\n  \"title\": \"{}\",\n  \"description\": \"{}\",\n  \"type\": \"object\",\n  \"properties\": {{\n{}\n  }},\n  \"required\": [\n{}\n  ]\n}}",
        escape_json(&schema.name),
        escape_json(&schema.description),
        properties,
        required
    )
}

fn json_schema_field(field: &SchemaField) -> String {
    match &field.field_type {
        FieldType::String => {
            let mut s = r#"{ "type": "string" }"#.to_string();
            if !matches!(field.format, FieldFormat::Plain) {
                s = match &field.format {
                    FieldFormat::Markdown => {
                        r#"{ "type": "string", "format": "markdown" }"#.to_string()
                    }
                    FieldFormat::Regex(r) => {
                        format!(r#"{{ "type": "string", "pattern": "{}" }}"#, escape_json(r))
                    }
                    _ => s,
                };
            }
            s
        }
        FieldType::Number => r#"{ "type": "number" }"#.to_string(),
        FieldType::Boolean => r#"{ "type": "boolean" }"#.to_string(),
        FieldType::Date => r#"{ "type": "string", "format": "date" }"#.to_string(),
        FieldType::Url => r#"{ "type": "string", "format": "uri" }"#.to_string(),
        FieldType::Email => r#"{ "type": "string", "format": "email" }"#.to_string(),
        FieldType::Phone => r#"{ "type": "string" }"#.to_string(),
        FieldType::Text => r#"{ "type": "string" }"#.to_string(),
        FieldType::Enum(values) => {
            let vals = values
                .iter()
                .map(|v| format!("\"{}\"", escape_json(v)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(r#"{{ "type": "string", "enum": [{}] }}"#, vals)
        }
        FieldType::Object(inner) => {
            let inner_schema = Schema {
                schema_id: "nested".into(),
                name: "Nested".into(),
                description: String::new(),
                version: "1".into(),
                domain: String::new(),
                created_at: String::new(),
                fields: inner.clone(),
            };
            let inner_json = to_json_schema(&inner_schema);
            inner_json.replace('\n', "\n    ")
        }
        FieldType::Array(inner) => {
            let item = array_item_type(inner);
            format!(
                r#"{{ "type": "array", "items": {} }}"#,
                json_schema_inner_type(item)
            )
        }
    }
}

fn json_schema_inner_type(field_type: &FieldType) -> String {
    match field_type {
        FieldType::String => r#"{ "type": "string" }"#.to_string(),
        FieldType::Number => r#"{ "type": "number" }"#.to_string(),
        FieldType::Boolean => r#"{ "type": "boolean" }"#.to_string(),
        FieldType::Date => r#"{ "type": "string", "format": "date" }"#.to_string(),
        FieldType::Url => r#"{ "type": "string", "format": "uri" }"#.to_string(),
        FieldType::Email => r#"{ "type": "string", "format": "email" }"#.to_string(),
        FieldType::Phone => r#"{ "type": "string" }"#.to_string(),
        FieldType::Text => r#"{ "type": "string" }"#.to_string(),
        FieldType::Enum(values) => {
            let vals = values
                .iter()
                .map(|v| format!("\"{}\"", escape_json(v)))
                .collect::<Vec<_>>()
                .join(", ");
            format!(r#"{{ "type": "string", "enum": [{}] }}"#, vals)
        }
        FieldType::Object(inner) => {
            let inner_schema = Schema {
                schema_id: "nested".into(),
                name: "Nested".into(),
                description: String::new(),
                version: "1".into(),
                domain: String::new(),
                created_at: String::new(),
                fields: inner.clone(),
            };
            to_json_schema(&inner_schema)
        }
        FieldType::Array(inner) => {
            let item = array_item_type(inner);
            format!(
                r#"{{ "type": "array", "items": {} }}"#,
                json_schema_inner_type(item)
            )
        }
    }
}

fn array_item_type(items: &[FieldType]) -> &FieldType {
    items.first().unwrap_or(&FieldType::String)
}

fn escape_json(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prospects_schema_round_trips_through_serde() {
        let s = prospects_schema();
        let json = serde_json::to_string(&s).unwrap();
        let back: Schema = serde_json::from_str(&json).unwrap();
        assert_eq!(s.schema_id, back.schema_id);
        assert_eq!(s.fields.len(), back.fields.len());
    }

    #[test]
    fn json_schema_output_contains_expected_fields() {
        let s = prospects_schema();
        let json = to_json_schema(&s);
        assert!(json.contains("prospects"));
        assert!(json.contains("company_name"));
        assert!(json.contains("contact_linkedin_url"));
        assert!(json.contains("\"type\": \"array\""));
    }

    #[test]
    fn entity_property_lookup_works() {
        let e = Entity {
            entity_id: "e1".into(),
            schema_id: "company".into(),
            source_id: "s1".into(),
            properties: vec![Property::new(
                "company_name",
                PropertyValue::String("Acme".into()),
            )],
            confidence: 1.0,
            extracted_at: String::new(),
        };
        assert_eq!(
            e.property("company_name").unwrap().as_string(),
            Some("Acme")
        );
    }

    #[test]
    fn canonical_subject_id_is_scoped_and_deterministic() {
        assert_eq!(
            canonical_subject_id("tascloud:acme", "deployment", "app-1"),
            Some("tascloud:acme/deployment/app-1".into())
        );
        assert_eq!(
            canonical_subject_id("tascloud:acme", "deployment", "app-1"),
            canonical_subject_id("tascloud:acme", "deployment", "app-1")
        );
    }

    #[test]
    fn canonical_subject_id_rejects_ambiguous_segments() {
        assert!(canonical_subject_id("", "deployment", "app-1").is_none());
        assert!(canonical_subject_id("tascloud/acme", "deployment", "app-1").is_none());
        assert!(canonical_subject_id("tascloud", " deployment", "app-1").is_none());
        assert!(canonical_subject_id("tascloud", "deployment", "app/1").is_none());
        assert!(canonical_subject_id("tascloud", "deployment", "app\t1").is_none());
    }

    #[test]
    fn canonical_key_escapes_path_segments_reversibly() {
        assert_eq!(
            canonical_key("src/lib%2F.rs"),
            Some("src%2Flib%252F.rs".into())
        );
        assert_eq!(
            canonical_key("src/über.rs"),
            Some("src%2F%C3%BCber.rs".into())
        );
        assert!(canonical_key(" src/lib.rs").is_none());
        assert!(canonical_key("bad\nkey").is_none());
    }

    #[test]
    fn canonical_entity_keeps_source_id_as_alias() {
        let entity = Entity::canonical(
            "tascloud:acme",
            "deployment",
            "app-1",
            "deployment",
            "meteroid:deployment:42",
            vec![Property::new(
                "status",
                PropertyValue::Enum("running".into()),
            )],
            1.0,
            "2026-08-16T00:00:00Z",
        )
        .expect("canonical segments are valid");

        assert_eq!(entity.entity_id, "tascloud:acme/deployment/app-1");
        assert_eq!(entity.source_id, "meteroid:deployment:42");
        assert_eq!(
            entity.property("status"),
            Some(&PropertyValue::Enum("running".into()))
        );
    }

    #[test]
    fn twin_edge_constants_have_one_canonical_spelling() {
        assert_eq!(twin_edge::SAME_AS, "same_as");
        assert_eq!(twin_edge::DECOMPOSES_TO, "decomposes_to");
        assert_eq!(twin_edge::DIVERGES_FROM, "diverges_from");
        assert_eq!(twin_edge::METERED_BY, "metered_by");
    }
}

#[cfg(all(test, feature = "native"))]
mod provenance_tests {
    use super::provenance::*;
    use super::{Policy, Standing, SOURCE_OF, SUPERSEDED_BY};
    use crate::Relationships;

    /// The scenario the talk opens with: one fact, three sources, one of them a patient-typed
    /// intake chat.
    fn allergy_case() -> Relationships {
        let mut rel = Relationships::new();
        support(
            &mut rel,
            "ep:ehr",
            "fact:penicillin-allergy",
            10,
            "structured allergy field",
        );
        support(
            &mut rel,
            "ep:lab-pdf",
            "fact:penicillin-allergy",
            11,
            "reaction noted in report",
        );
        support(
            &mut rel,
            "ep:intake-chat",
            "fact:penicillin-allergy",
            12,
            "patient said so",
        );
        tag(&mut rel, "ep:ehr", "verified");
        tag(&mut rel, "ep:ehr", "clinical");
        tag(&mut rel, "ep:lab-pdf", "verified");
        tag(&mut rel, "ep:lab-pdf", "clinical");
        tag(&mut rel, "ep:intake-chat", "unconfirmed");
        rel
    }

    #[test]
    fn a_fact_can_have_many_sources() {
        // The thing `Entity::source_id: String` structurally cannot express.
        let rel = allergy_case();
        let mut sources = sources_of(&rel, "fact:penicillin-allergy");
        sources.sort();
        assert_eq!(sources, vec!["ep:ehr", "ep:intake-chat", "ep:lab-pdf"]);
    }

    #[test]
    fn tags_project_from_the_episodes_and_are_not_stored_on_the_fact() {
        let rel = allergy_case();
        let tags = tags_of(&rel, "fact:penicillin-allergy");
        assert!(tags.contains("clinical"));
        assert!(
            tags.contains("unconfirmed"),
            "the chat's tag reaches the fact"
        );
        // Nothing was written against the fact itself — projection, not a copy.
        assert!(rel
            .objects_of("fact:penicillin-allergy", "tagged")
            .is_empty());
    }

    #[test]
    fn the_safety_policy_blocks_on_one_unconfirmed_source() {
        let mut rel = allergy_case();
        let unconfirmed = Policy::NoEpisode("unconfirmed".into());
        assert!(
            !satisfies(&rel, "fact:penicillin-allergy", &unconfirmed),
            "two clinical sources do not excuse the third"
        );
        // Drop the chat and it clears.
        forget_episode(&mut rel, "ep:intake-chat");
        assert!(satisfies(&rel, "fact:penicillin-allergy", &unconfirmed));
    }

    #[test]
    fn every_and_any_are_different_questions() {
        let rel = allergy_case();
        assert!(satisfies(
            &rel,
            "fact:penicillin-allergy",
            &Policy::AnyEpisode("clinical".into())
        ));
        assert!(!satisfies(
            &rel,
            "fact:penicillin-allergy",
            &Policy::EveryEpisode("clinical".into())
        ));
    }

    #[test]
    fn a_policy_over_an_unsupported_fact_does_not_pass_by_vacuity() {
        let rel = Relationships::new();
        assert!(!satisfies(
            &rel,
            "fact:nothing",
            &Policy::EveryEpisode("verified".into())
        ));
        assert!(!satisfies(
            &rel,
            "fact:nothing",
            &Policy::AnyEpisode("verified".into())
        ));
    }

    #[test]
    fn the_reflection_steps_why_survives() {
        let rel = allergy_case();
        let t = rel
            .tuple("ep:intake-chat", SOURCE_OF, "fact:penicillin-allergy")
            .unwrap();
        assert_eq!(t.context, "patient said so");
    }

    #[test]
    fn deletion_keeps_a_fact_another_source_still_supports() {
        // The talk's deletion diagram: fact 1 survives on the EHR, fact 2 has no parent left.
        let mut rel = allergy_case();
        support(
            &mut rel,
            "ep:intake-chat",
            "fact:contact-preference",
            12,
            "typed by patient",
        );

        let orphaned = forget_episode(&mut rel, "ep:intake-chat");
        assert_eq!(orphaned, vec!["fact:contact-preference"]);
        assert_eq!(
            sources_of(&rel, "fact:penicillin-allergy").len(),
            2,
            "still supported"
        );
        // And nothing of the erased episode remains — erasure, not invalidation.
        assert!(rel
            .tuple("ep:intake-chat", SOURCE_OF, "fact:penicillin-allergy")
            .is_none());
    }

    #[test]
    fn superseding_keeps_the_old_answer_readable_at_its_own_time() {
        let mut rel = Relationships::new();
        support(&mut rel, "ep:order", "fact:likes-adidas", 5, "bought them");
        supersede(
            &mut rel,
            "fact:likes-adidas",
            "fact:returned-adidas",
            "ep:return",
            20,
            "returned them",
        );

        assert!(
            sources_of(&rel, "fact:likes-adidas").is_empty(),
            "no longer current"
        );
        assert_eq!(
            sources_at(&rel, "fact:likes-adidas", 10),
            vec!["ep:order"],
            "true at day 10"
        );
        assert_eq!(sources_of(&rel, "fact:returned-adidas"), vec!["ep:return"]);
    }

    #[test]
    fn a_merge_inherits_every_parents_sources() {
        // "J. Smith" and "John Smith" resolve to one identity; dropping either side's lineage is
        // the silent loss this layer exists to prevent.
        let mut rel = Relationships::new();
        support(&mut rel, "ep:a", "fact:j-smith", 1, "initials");
        support(&mut rel, "ep:b", "fact:john-smith", 2, "full name");

        assert_eq!(merge_facts(&mut rel, "fact:john-smith", "fact:j-smith"), 1);
        let mut sources = sources_of(&rel, "fact:john-smith");
        sources.sort();
        assert_eq!(sources, vec!["ep:a", "ep:b"]);
        // And the inherited edge kept its reason.
        assert_eq!(
            rel.tuple("ep:a", SOURCE_OF, "fact:john-smith")
                .unwrap()
                .context,
            "initials"
        );
    }

    /// A price corrected twice. `resolve` follows the whole chain, not one hop — the walk
    /// `supersede` alone never had, which is why an agent holding the original id could not find
    /// out what replaced it.
    #[test]
    fn a_resolved_chain_returns_the_newest_standing_fact() {
        let mut rel = Relationships::new();
        support(&mut rel, "ep:quote", "fact:price-10", 1, "first quote");
        supersede(
            &mut rel,
            "fact:price-10",
            "fact:price-12",
            "ep:repricing",
            5,
            "repriced",
        );
        supersede(
            &mut rel,
            "fact:price-12",
            "fact:price-15",
            "ep:contract",
            9,
            "contract signed at 15",
        );

        assert_eq!(
            resolve(&rel, "fact:price-10").one(),
            Some("fact:price-15"),
            "two hops, not one"
        );
        assert_eq!(resolve(&rel, "fact:price-12").one(), Some("fact:price-15"));
        assert_eq!(
            resolve(&rel, "fact:price-15").one(),
            Some("fact:price-15"),
            "current truth resolves to itself"
        );
    }

    #[test]
    fn an_id_nothing_ever_corrected_stands_by_itself() {
        let rel = Relationships::new();
        assert_eq!(
            resolve(&rel, "fact:never-seen").one(),
            Some("fact:never-seen"),
            "absence of a correction is not absence of the fact — that is sources_of's question"
        );
    }

    /// The append-only claim, checked rather than asserted in prose: after resolution the old
    /// fact's whole record is still there — when it held, which episode justified it, what
    /// replaced it and why.
    #[test]
    fn history_remains_readable_after_resolution() {
        let mut rel = Relationships::new();
        support(&mut rel, "ep:order", "fact:likes-adidas", 5, "bought them");
        supersede(
            &mut rel,
            "fact:likes-adidas",
            "fact:returned-adidas",
            "ep:return",
            20,
            "returned them",
        );
        assert_eq!(
            resolve(&rel, "fact:likes-adidas").one(),
            Some("fact:returned-adidas")
        );

        // The old belief, at its own time, with the episode that justified it.
        assert_eq!(sources_at(&rel, "fact:likes-adidas", 10), vec!["ep:order"]);
        assert!(sources_of(&rel, "fact:likes-adidas").is_empty());
        // The correction edge carries its reason, and reads in agentic-memory's direction too.
        let edge = rel
            .tuple("fact:likes-adidas", SUPERSEDED_BY, "fact:returned-adidas")
            .unwrap();
        assert_eq!(edge.context, "returned them");
        assert_eq!(edge.valid_from, 20);
        assert_eq!(
            rel.expand(SUPERSEDED_BY, "fact:returned-adidas"),
            vec!["fact:likes-adidas"],
            "what did this correct"
        );
        // And the retracted support edge is still in the audit face — closed, not deleted.
        let retracted = rel
            .tuple("ep:order", SOURCE_OF, "fact:likes-adidas")
            .unwrap();
        assert_eq!(retracted.invalid_at, Some(20));
    }

    /// Two replicas each corrected the same fact and then corrected each other's answer back —
    /// writable in an append-only log nobody serializes. The walk must stop and say so.
    #[test]
    fn a_supersede_cycle_terminates_and_is_reported_as_one() {
        let mut rel = Relationships::new();
        supersede(&mut rel, "fact:a", "fact:b", "ep:1", 1, "b corrects a");
        supersede(&mut rel, "fact:b", "fact:c", "ep:2", 2, "c corrects b");
        supersede(
            &mut rel,
            "fact:c",
            "fact:a",
            "ep:3",
            3,
            "a again — replicas disagreed",
        );

        match resolve(&rel, "fact:a") {
            Standing::Cycle(members) => assert_eq!(members, vec!["fact:a", "fact:b", "fact:c"]),
            other => panic!("nothing in a cycle stands un-superseded: {other:?}"),
        }
        assert!(
            resolve(&rel, "fact:a").one().is_none(),
            "a cycle is not a resolved answer"
        );
        // A tail leading into the cycle terminates too, and reports the whole walk.
        supersede(&mut rel, "fact:tail", "fact:a", "ep:0", 0, "into the loop");
        match resolve(&rel, "fact:tail") {
            Standing::Cycle(members) => {
                assert_eq!(members, vec!["fact:a", "fact:b", "fact:c", "fact:tail"])
            }
            other => panic!("the tail cannot resolve either: {other:?}"),
        }
    }

    /// A fork is two standing facts, and this walk hands back both. Choosing between them by
    /// traversal order would be the bare last-write-wins `merge_B_order_matters` disproves;
    /// choosing by a linear order is `resolve_by_max`, a separate and explicit step.
    #[test]
    fn a_fork_returns_every_standing_branch_rather_than_picking_one() {
        let mut rel = Relationships::new();
        supersede(
            &mut rel,
            "fact:title-ceo",
            "fact:title-chairman",
            "ep:hr",
            5,
            "hr record",
        );
        supersede(
            &mut rel,
            "fact:title-ceo",
            "fact:title-founder",
            "ep:chat",
            5,
            "said in chat",
        );

        match resolve(&rel, "fact:title-ceo") {
            Standing::Facts(facts) => assert_eq!(
                facts,
                vec!["fact:title-chairman", "fact:title-founder"],
                "both branches stand"
            ),
            other => panic!("neither branch is superseded: {other:?}"),
        }
        assert!(resolve(&rel, "fact:title-ceo").one().is_none());
    }

    /// A branch that cycles contributes no standing fact, but does not swallow a branch that
    /// terminates — the case the `Cycle` variant must NOT fire on.
    #[test]
    fn a_cyclic_branch_does_not_hide_a_branch_that_stands() {
        let mut rel = Relationships::new();
        supersede(&mut rel, "fact:root", "fact:good", "ep:1", 1, "settled");
        supersede(&mut rel, "fact:root", "fact:loop-a", "ep:2", 1, "contested");
        supersede(
            &mut rel,
            "fact:loop-a",
            "fact:loop-b",
            "ep:3",
            2,
            "and back",
        );
        supersede(
            &mut rel,
            "fact:loop-b",
            "fact:loop-a",
            "ep:4",
            3,
            "and forth",
        );

        assert_eq!(resolve(&rel, "fact:root").one(), Some("fact:good"));
    }

    /// Contract §3, the same `merge_BU_converges` shape `merge_facts` cites: the corrections are
    /// an unordered set of appends, so replicas that received them in different orders must
    /// resolve to the same answer. Traversal order is NOT stable here — `objects_of` scans the
    /// store in insertion order — which is exactly why `resolve` sorts before returning.
    #[test]
    fn resolution_is_order_free_over_the_order_corrections_were_appended() {
        const CORRECTIONS: [(&str, &str, &str, i64); 3] = [
            ("fact:v1", "fact:v2", "ep:2", 5),
            ("fact:v2", "fact:v3", "ep:3", 9),
            ("fact:v3", "fact:v4", "ep:4", 12),
        ];
        let replica = |delivery: &[usize]| {
            let mut rel = Relationships::new();
            support(&mut rel, "ep:1", "fact:v1", 1, "first");
            for &i in delivery {
                let (old, new, episode, at) = CORRECTIONS[i];
                supersede(&mut rel, old, new, episode, at, "correction");
            }
            rel
        };

        let in_order = replica(&[0, 1, 2]);
        let reversed = replica(&[2, 1, 0]);
        let shuffled = replica(&[1, 2, 0]);

        assert_eq!(resolve(&in_order, "fact:v1"), resolve(&reversed, "fact:v1"));
        assert_eq!(resolve(&in_order, "fact:v1"), resolve(&shuffled, "fact:v1"));
        assert_eq!(resolve(&in_order, "fact:v1").one(), Some("fact:v4"));
        // And the fork case converges too, where the answer is a set rather than one id.
        let mut left = Relationships::new();
        supersede(&mut left, "fact:f", "fact:x", "ep:a", 1, "x");
        supersede(&mut left, "fact:f", "fact:y", "ep:b", 1, "y");
        let mut right = Relationships::new();
        supersede(&mut right, "fact:f", "fact:y", "ep:b", 1, "y");
        supersede(&mut right, "fact:f", "fact:x", "ep:a", 1, "x");
        assert_eq!(resolve(&left, "fact:f"), resolve(&right, "fact:f"));
    }

    /// The gap the correction-edge inheritance closes. Entity resolution merged away a fact that
    /// had already been corrected; without the forward copy the survivor answers `resolve` with
    /// itself — stale context handed out through the very id the caller was told to use, and with
    /// no supporting episode left to warn on, because `supersede` closed those on the old id.
    #[test]
    fn a_superseded_fact_merged_into_a_survivor_keeps_its_correction_chain() {
        let mut rel = Relationships::new();
        support(&mut rel, "ep:crm", "fact:hq-hobart", 1, "crm record");
        supersede(
            &mut rel,
            "fact:hq-hobart",
            "fact:hq-launceston",
            "ep:filing",
            5,
            "company filing",
        );

        assert!(
            sources_of(&rel, "fact:hq-hobart").is_empty(),
            "the correction closed every support, so the correction edge is all there is to carry"
        );
        assert_eq!(
            merge_facts(&mut rel, "fact:acme-hq", "fact:hq-hobart"),
            1,
            "one edge inherited, and it is not a SOURCE_OF edge"
        );
        assert_eq!(
            resolve(&rel, "fact:acme-hq").one(),
            Some("fact:hq-launceston"),
            "the survivor inherits the correction, not the answer that was corrected"
        );
        assert_eq!(
            rel.tuple("fact:acme-hq", SUPERSEDED_BY, "fact:hq-launceston")
                .unwrap()
                .context,
            "company filing",
            "and the reason travelled with the edge"
        );
    }

    /// `from` in the middle of a chain: both copies land and compose, so the survivor is reachable
    /// from the head and resolves through to the tail.
    #[test]
    fn a_survivor_merged_mid_chain_resolves_through_both_of_its_ends() {
        let mut rel = Relationships::new();
        supersede(
            &mut rel,
            "fact:v1",
            "fact:dup",
            "ep:2",
            2,
            "first correction",
        );
        supersede(
            &mut rel,
            "fact:dup",
            "fact:v3",
            "ep:3",
            3,
            "second correction",
        );

        assert_eq!(
            merge_facts(&mut rel, "fact:canonical", "fact:dup"),
            2,
            "one correction edge at each end; `dup`'s support was closed by the second correction"
        );
        assert_eq!(
            resolve(&rel, "fact:canonical").one(),
            Some("fact:v3"),
            "forward end: the survivor is not the standing answer, v3 is"
        );
        assert_eq!(
            rel.expand(SUPERSEDED_BY, "fact:canonical"),
            vec!["fact:v1"],
            "reverse end: what the survivor corrected"
        );
        assert_eq!(
            resolve(&rel, "fact:v1").one(),
            Some("fact:v3"),
            "and the walk from the head still lands on one answer"
        );
    }

    /// Substituting the survivor for the merged-away id turns a one-hop chain between them into
    /// `into -> into`. `resolve` would read that as a cycle and report that nothing stands, so the
    /// merge must never write it — in either direction, since the survivor can be the correction
    /// or the thing corrected.
    #[test]
    fn merging_a_fact_with_its_own_correction_never_writes_a_self_edge() {
        // The survivor IS the correction: `old -> new`, merge `old` into `new`.
        let mut into_the_new = Relationships::new();
        supersede(
            &mut into_the_new,
            "fact:old",
            "fact:new",
            "ep:1",
            1,
            "corrected",
        );
        assert_eq!(
            merge_facts(&mut into_the_new, "fact:new", "fact:old"),
            0,
            "the only edge to inherit already points at the survivor"
        );
        assert!(into_the_new
            .tuple("fact:new", SUPERSEDED_BY, "fact:new")
            .is_none());
        assert_eq!(
            resolve(&into_the_new, "fact:new").one(),
            Some("fact:new"),
            "still stands — not a one-member cycle"
        );

        // The survivor is what WAS corrected: `old -> new`, merge `new` into `old`.
        let mut into_the_old = Relationships::new();
        supersede(
            &mut into_the_old,
            "fact:old",
            "fact:new",
            "ep:1",
            1,
            "corrected",
        );
        assert_eq!(
            merge_facts(&mut into_the_old, "fact:old", "fact:new"),
            1,
            "the support edge carries; the correction edge would be a self-edge and is dropped"
        );
        assert!(into_the_old
            .tuple("fact:old", SUPERSEDED_BY, "fact:old")
            .is_none());
        assert_eq!(
            resolve(&into_the_old, "fact:old").one(),
            Some("fact:new"),
            "the pre-existing chain is untouched"
        );
    }

    /// `from` is the NEW end: a walk that used to stop at it must now also reach the survivor. It
    /// reaches both, because the store holds no statement that the two ids are one node — and both
    /// ARE the answer, so returning the pair is the fork shape, not a loss. Picking one by
    /// traversal order is the bare last-write-wins `merge_B_order_matters` disproves.
    #[test]
    fn merging_the_new_end_of_a_chain_keeps_the_older_walk_reaching_the_survivor() {
        let mut rel = Relationships::new();
        supersede(
            &mut rel,
            "fact:title-ceo",
            "fact:title-chair",
            "ep:hr",
            5,
            "hr record",
        );

        assert_eq!(
            merge_facts(&mut rel, "fact:title-chairman", "fact:title-chair"),
            2,
            "the support edge and the reverse correction edge"
        );
        match resolve(&rel, "fact:title-ceo") {
            Standing::Facts(facts) => assert_eq!(
                facts,
                vec!["fact:title-chair", "fact:title-chairman"],
                "both name the same corrected fact"
            ),
            other => panic!("neither is superseded: {other:?}"),
        }
        assert_eq!(
            rel.tuple("fact:title-ceo", SUPERSEDED_BY, "fact:title-chairman")
                .unwrap()
                .context,
            "hr record"
        );
    }

    /// First value seeds: a merge delivered twice writes nothing the second time and cannot
    /// rewrite an edge's window or reason. This is the property that makes the order-freedom below
    /// hold for edge *metadata* and not only for the edge set.
    #[test]
    fn a_replayed_merge_inherits_nothing_and_rewrites_nothing() {
        let mut rel = Relationships::new();
        support(&mut rel, "ep:a", "fact:dup", 1, "seen");
        supersede(
            &mut rel,
            "fact:head",
            "fact:dup",
            "ep:b",
            2,
            "corrected into the dup",
        );

        assert_eq!(
            merge_facts(&mut rel, "fact:keep", "fact:dup"),
            3,
            "two supports and the reverse correction edge"
        );
        assert_eq!(
            merge_facts(&mut rel, "fact:keep", "fact:dup"),
            0,
            "idempotent — everything already holds"
        );
        assert_eq!(
            rel.tuple("ep:a", SOURCE_OF, "fact:keep").unwrap().context,
            "seen"
        );
        assert_eq!(
            rel.tuple("ep:a", SOURCE_OF, "fact:keep")
                .unwrap()
                .valid_from,
            1,
            "the inherited window is the one it was inherited with"
        );
    }

    /// Contract §3 for the merge itself. Entity-resolution decisions arrive as an unordered set on
    /// each replica, so replicas that made the same merges in different orders must hold the same
    /// graph — every edge, its window and its reason, not just the `resolve` answer — and answer
    /// `resolve` identically. The merges here are the shape entity resolution produces: several
    /// duplicates collapsing into their canonical ids, no merge feeding another (chained merges do
    /// not commute and never have, see `merge_facts`'s doc).
    #[test]
    fn merge_inheritance_is_order_free_over_the_order_the_merges_ran() {
        const MERGES: [(&str, &str); 3] = [
            ("fact:person", "fact:p-alias"),
            ("fact:role", "fact:r-alias"),
            ("fact:person", "fact:p-second-alias"),
        ];
        let replica = |delivery: &[usize]| {
            let mut rel = Relationships::new();
            support(&mut rel, "ep:a", "fact:p-alias", 1, "alias seen");
            support(&mut rel, "ep:b", "fact:p-second-alias", 2, "another alias");
            supersede(
                &mut rel,
                "fact:p-alias",
                "fact:p-corrected",
                "ep:c",
                3,
                "corrected",
            );
            supersede(
                &mut rel,
                "fact:r-older",
                "fact:r-alias",
                "ep:d",
                4,
                "role learned",
            );
            for &i in delivery {
                let (into, from) = MERGES[i];
                merge_facts(&mut rel, into, from);
            }
            // The whole holding graph, with each edge's window and reason — not just the answer,
            // so a divergence in metadata cannot hide behind a matching resolve.
            let mut edges: Vec<String> = rel
                .tuples()
                .iter()
                .filter(|t| t.holds_now())
                .map(|t| {
                    format!(
                        "{} {} {} @{} ({})",
                        t.subject, t.relation, t.object, t.valid_from, t.context
                    )
                })
                .collect();
            edges.sort();
            (
                edges,
                resolve(&rel, "fact:person"),
                resolve(&rel, "fact:r-older"),
            )
        };

        let in_order = replica(&[0, 1, 2]);
        assert_eq!(in_order, replica(&[2, 1, 0]));
        assert_eq!(in_order, replica(&[1, 2, 0]));
        assert_eq!(in_order, replica(&[1, 0, 2]));
        // And it is the right answer, not merely a stable one.
        assert_eq!(
            in_order.1.one(),
            Some("fact:p-corrected"),
            "the survivor inherited the correction its alias carried"
        );
        assert_eq!(
            in_order.2,
            Standing::Facts(vec!["fact:r-alias".into(), "fact:role".into()]),
            "the merged-away new end and the survivor both stand"
        );
    }

    /// The one shape a merge cannot make nice, pinned rather than left to be discovered. Merging an
    /// id into something two or more corrections downstream asserts that the end of a chain is its
    /// start; the quotient graph that produces is a cycle, and `resolve` answers it as one instead
    /// of guessing. The contradiction is between the merge and the chain, not inside `merge_facts`
    /// — and the one-hop version of it is the self-edge case, which IS dropped.
    #[test]
    fn a_merge_across_two_corrections_reports_the_contradiction_it_asserts() {
        let mut rel = Relationships::new();
        supersede(&mut rel, "fact:v1", "fact:v2", "ep:2", 2, "first");
        supersede(&mut rel, "fact:v2", "fact:v3", "ep:3", 3, "second");

        assert_eq!(merge_facts(&mut rel, "fact:v3", "fact:v1"), 1);
        match resolve(&rel, "fact:v3") {
            Standing::Cycle(members) => assert_eq!(members, vec!["fact:v2", "fact:v3"]),
            other => panic!("v3 -> v2 -> v3 once v1 and v3 are asserted to be one id: {other:?}"),
        }
    }

    #[test]
    fn re_supporting_after_invalidation_revives_one_edge_not_two() {
        let mut rel = Relationships::new();
        support(&mut rel, "ep:x", "fact:f", 1, "first");
        invalidate(&mut rel, "fact:f", 5);
        support(&mut rel, "ep:x", "fact:f", 9, "seen again");
        assert_eq!(
            sources_of(&rel, "fact:f"),
            vec!["ep:x"],
            "one edge, not a duplicate"
        );
        assert!(
            sources_at(&rel, "fact:f", 7).is_empty(),
            "still absent in the gap"
        );
    }

    #[test]
    fn noisy_or_beats_max_for_two_independent_sources_and_max_matches_the_strongest_one() {
        let mut rel = Relationships::new();
        support_weighted(&mut rel, "ep:weak", "fact:f", 1, "weak read", 0.4);
        support_weighted(&mut rel, "ep:strong", "fact:f", 2, "strong read", 0.7);
        let a = source_weights(&rel, "fact:f");
        let mut b_reversed = source_weights(&rel, "fact:f");
        b_reversed.reverse();
        assert_eq!(
            confidence_noisy_or(&a),
            confidence_noisy_or(&b_reversed),
            "noisy-or is order-independent"
        );
        assert!(
            confidence_noisy_or(&a) > confidence_max(&a),
            "two independent sources must combine into more confidence than the best one alone: {a:?}"
        );
        assert!(
            (confidence_max(&a) - 0.7).abs() < 1e-9,
            "max must equal the single strongest source's own weight"
        );
    }

    #[test]
    fn unweighted_support_defaults_to_full_trust() {
        let mut rel = Relationships::new();
        support(
            &mut rel,
            "ep:x",
            "fact:f",
            1,
            "plain support, no weight given",
        );
        let weights = source_weights(&rel, "fact:f");
        assert_eq!(weights, vec![("ep:x".to_string(), 1.0)]);
    }

    #[test]
    fn resolve_weighted_keeps_every_forked_branch_ordered_by_score() {
        let mut rel = Relationships::new();
        // Two independent corrections of the same original fact — a genuine fork, not a chain.
        // Built directly (not via `supersede`, whose own `by_episode` support is unweighted —
        // full 1.0 — which would saturate noisy-or to 1.0 on both branches regardless of any
        // other source's weight, defeating the point of this test).
        invalidate(&mut rel, "fact:orig", 1);
        rel.relate_with("fact:orig", SUPERSEDED_BY, "fact:a", 1, "branch a");
        rel.relate_with("fact:orig", SUPERSEDED_BY, "fact:b", 2, "branch b");
        support_weighted(
            &mut rel,
            "ep:a-strong",
            "fact:a",
            3,
            "strong support for a",
            0.9,
        );
        support_weighted(
            &mut rel,
            "ep:b-weak",
            "fact:b",
            4,
            "weak support for b",
            0.2,
        );

        let scored = resolve_weighted(&rel, "fact:orig");
        let names: Vec<&str> = scored.iter().map(|(f, _)| f.as_str()).collect();
        assert_eq!(
            names,
            vec!["fact:a", "fact:b"],
            "both branches must survive — resolve_weighted never drops a standing fact: {scored:?}"
        );
        assert!(
            scored[0].1 > scored[1].1,
            "the higher-weighted branch must sort first: {scored:?}"
        );
    }

    #[test]
    fn a_disproven_fact_is_distinguishable_from_one_with_no_sources_at_all() {
        let mut rel = Relationships::new();
        support(&mut rel, "ep:x", "fact:contested", 1, "initial claim");
        tag(&mut rel, "ep:x", "disproven");

        assert!(
            satisfies(
                &rel,
                "fact:contested",
                &Policy::AnyEpisode("disproven".to_string())
            ),
            "a fact with a disproven-tagged source must satisfy the disproven policy"
        );
        assert!(
            !satisfies(
                &rel,
                "fact:never-asserted",
                &Policy::AnyEpisode("disproven".to_string())
            ),
            "a fact with zero sources must not satisfy AnyEpisode — absence is not disproof"
        );
        assert_eq!(super::CONTRADICTS, "contradicts");
    }
}

#[cfg(all(test, feature = "native"))]
mod tracker_tests {
    use super::tracker_ontology;
    use crate::FieldType;
    use crate::OntologyStore;

    #[test]
    fn the_tracker_loads_into_the_store_as_rows() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_ontology(&tracker_ontology());
        // Object types are rows, not Rust types — the whole point of the steer.
        for id in ["ot.issue", "ot.team", "ot.cycle", "ot.comment"] {
            assert!(
                store
                    .get_row::<crate::ObjectType>("object_type", id)
                    .is_some(),
                "{id} did not land"
            );
        }
        assert!(
            !store.search_by_token("object_type", "Issue").is_empty(),
            "indexed by name"
        );
    }

    #[test]
    fn priority_is_data_with_its_allowed_values_in_the_type() {
        let ont = tracker_ontology();
        let vt = ont
            .value_types
            .iter()
            .find(|v| v.value_type_id == "vt.priority")
            .unwrap();
        match &vt.base_type {
            FieldType::Enum(values) => {
                assert_eq!(values.len(), 5);
                assert!(values.contains(&"urgent".to_string()));
            }
            other => panic!("priority should carry its own value set: {other:?}"),
        }
    }

    #[test]
    fn every_link_and_action_an_object_names_actually_exists() {
        // A catalogue that references ids nothing defines is the failure mode a hand-written
        // schema hides until something traverses it.
        let ont = tracker_ontology();
        for ot in &ont.object_types {
            for l in &ot.link_type_ids {
                assert!(
                    ont.link_types.iter().any(|lt| &lt.link_type_id == l),
                    "{} names missing link {l}",
                    ot.name
                );
            }
            for a in &ot.action_type_ids {
                assert!(
                    ont.action_types.iter().any(|at| &at.action_type_id == a),
                    "{} names missing action {a}",
                    ot.name
                );
            }
        }
    }

    #[test]
    fn the_actions_effects_name_properties_the_issue_has() {
        let ont = tracker_ontology();
        let issue = ont
            .object_types
            .iter()
            .find(|o| o.object_type_id == "ot.issue")
            .unwrap();
        let names: Vec<&str> = issue
            .property_types
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        for at in &ont.action_types {
            for e in &at.effects {
                if let crate::ActionEffect::SetProperty { property_name, .. } = e {
                    assert!(
                        names.contains(&property_name.as_str()),
                        "{} sets unknown property {property_name}",
                        at.name
                    );
                }
            }
        }
    }
}

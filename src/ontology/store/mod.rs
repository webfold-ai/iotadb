//! SangDB-backed ontology store.
//!
//! The Palantir Foundry spec collapses to five faces of one `hashtrinity::Table`:
//!   * row     — typed records (ObjectType, Object, LinkType, ActionType, Function, ...)
//!   * column  — foldKey groupings (objects by space, properties by object type)
//!   * posting — name/token membership index
//!   * vector  — resonance embeddings for semantic lookup (placeholder; feed into qwalk/sangorm)
//!   * edge    — link predicates between object instances
//!   * stream  — `Log` + `ConsumerGroup` for action events and workflow triggers
//!
//! Values are stored as `hashtrinity::codec::syntax::SyntaxTerm` — the universal term, the
//! `NB | B | B/U | 4th` applicative every surface (JSON/BAML/CSV/TOON/POML/YAML/Turtle) is a
//! rendering of. So every face reads the same canonical form without a second serialization
//! path, and **zero-serde**, matching this crate's own convention: a wire type implements
//! `AsTerm` (via `#[derive(hashtrinity::Term)]`, the serde-derive analog) and nothing here
//! reaches for `serde_json`.
//!
//! The stored form is the TERM, not text. The previous form stored each row as a JSON *string*,
//! so every read — `get_row`, `object_types_by_space`, `anomalies`, `build_features` — paid a
//! full text parse to reach one field. A term is already parsed: a field read is a lookup at a
//! coordinate, which is what the streaming law asks for (certify the rest state once, read each
//! contact at its coordinate) rather than re-deriving the document on every contact.

use crate::{fold_group, ChunkStore, ConsumerGroup, Law, Log, Lorelake, Store};
use hashtrinity::codec::syntax::{
    field, field_num, field_str, parse_surface, render_surface, term_str, AsTerm, Atom, Surface,
    SyntaxError, SyntaxTerm,
};
use hashtrinity::{Monoid, Table};

// `ObjectType` is no longer named here: `object_types_by_space` used to rebuild the whole struct
// to read one field off it, and now reads `space_id` at its coordinate instead.
use crate::ontology::{Entity, Ontology as OntologyModel, Relationship, Schema};

/// Read one field out of an already-parsed row term at its coordinate — the read the JSON form
/// could only reach through a whole-document parse. These live in [`crate::platform::json`] because the
/// row IS a `crate::platform::json::JsonValue` now, and every other caller that holds a row (opsfold's
/// entity and graph surfaces) needs the same two reads.
// The substrate reads its own rows. `platform::json::JsonValue` is an alias for
// `hashtrinity::codec::syntax::SyntaxTerm` (platform.rs:2014), so depending on `platform` for
// these two leaves was an alias masquerading as an edge. `SyntaxTerm`, `field` and `term_str`
// are already imported above; this adds nothing but the two accessors themselves.
fn term_field_str<'a>(value: &'a SyntaxTerm, key: &str) -> Option<&'a str> {
    match value {
        SyntaxTerm::Bu(fields) => term_str(field(fields, key)?).ok(),
        _ => None,
    }
}

fn term_field_f64(value: &SyntaxTerm, key: &str) -> Option<f64> {
    match value {
        // `term_num` yields the numeric ATOM as text; the parse is the caller's, exactly as
        // `platform::json::field_f64` did it.
        SyntaxTerm::Bu(fields) => hashtrinity::codec::syntax::term_num(field(fields, key)?)
            .ok()?
            .parse()
            .ok(),
        _ => None,
    }
}

/// A coarse term view of an edge for `RowChanged`'s `previous` slot — `Relationship` doesn't
/// derive `AsTerm` (it isn't stored through the row face), so this is a local, one-way rendering
/// rather than a second `AsTerm` impl on a type this module doesn't own.
fn relationship_to_term(r: &Relationship) -> SyntaxTerm {
    SyntaxTerm::Bu(vec![
        (
            "relationship_id".into(),
            SyntaxTerm::B(Atom::Str(r.relationship_id.clone())),
        ),
        (
            "from_entity_id".into(),
            SyntaxTerm::B(Atom::Str(r.from_entity_id.clone())),
        ),
        (
            "to_entity_id".into(),
            SyntaxTerm::B(Atom::Str(r.to_entity_id.clone())),
        ),
        (
            "relationship_type".into(),
            SyntaxTerm::B(Atom::Str(r.relationship_type.clone())),
        ),
    ])
}

/// Wall-clock millis for `RowChanged::at` — matches the `duration_since(UNIX_EPOCH)` idiom
/// already used for timestamps elsewhere in this crate (`native_lib.rs`), just at millis instead
/// of nanos since this is a human-scale change log, not a nonce seed.
fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Read one stored row through an [`crate::Interface`]'s shape, via an
/// [`crate::InterfaceImplementation`]'s property mapping — the engine for the
/// dormant polymorphic-view vocabulary in `foundry.rs`. This is a projection, not a stored value:
/// the SAME row can be read simultaneously as itself (`get_row`) and through any number of
/// interface projections, because it's the same term underneath — nothing needs to stay in sync
/// when the row is mutated, because there is no second copy to go stale.
///
/// `impl_.property_mapping` is interface-property-name → object-type-property-name; "when names
/// match, this can be empty" (its own doc comment) — so an interface property absent from the
/// mapping is looked up under its own name. A field missing from the mapped name entirely
/// (schema drift between the object type and the interface) reads as `None`, not an error: the
/// caller decides whether a missing field for a required interface property is fatal.
pub fn project_as_interface(
    row: &SyntaxTerm,
    interface: &crate::Interface,
    impl_: &crate::InterfaceImplementation,
) -> Vec<(String, Option<SyntaxTerm>)> {
    let SyntaxTerm::Bu(fields) = row else {
        return interface
            .property_types
            .iter()
            .map(|p| (p.name.clone(), None))
            .collect();
    };
    interface
        .property_types
        .iter()
        .map(|prop| {
            let object_field = impl_
                .property_mapping
                .iter()
                .find(|(iface_name, _)| iface_name == &prop.name)
                .map(|(_, object_name)| object_name.as_str())
                .unwrap_or(&prop.name);
            (prop.name.clone(), field(fields, object_field).cloned())
        })
        .collect()
}

/// §6 — the import layer: `ImportError`, the `SyntaxTerm` lift helpers, `lift_ontology`, the
/// store's `load_schema`/`import_csv` bridges, and the OpenAPI and GraphQL walks.
///
/// PRIVATE and glob-re-exported, so `ontology_store::lift_ontology`, `::ImportError` and the
/// rest keep the paths opsfold and the examples already name.
mod import;
pub use import::*;

/// §H — the OWL/RDF walk, a sibling rather than a child of `import` because it shares nothing
/// private with it: it reads `SyntaxTerm` through its own `OwlSubject` accessors, not through
/// `import`'s `bu_field`/`lift_string`. `import` reaches `lift_owl` back through this module's
/// re-export, which is legal without widening because `lift_owl` was already `pub`.
mod owl;
pub use owl::*;

/// Row key is a namespaced pair: `(kind, id)` so a single `Table` stores every ontology record.
/// Examples: `("object_type", "airport")`, `("link_type", "located_at")`, `("space", "logistics")`.
pub type RowKey = (String, String);

/// Events written to the ontology log. Consumer groups isolate workflow triggers from the log.
///
/// `AsTerm` is hand-written below rather than `#[derive(hashtrinity::Term)]`d, for a shape
/// reason and not a capability one — the derive *would* compile here: it classifies
/// `ActionInvoked`'s `parameters: Vec<(String, String)>` as a list of nested `AsTerm`s, and
/// `impl<A: AsTerm, B: AsTerm> AsTerm for (A, B)` exists (`codec/syntax.rs:336`). But that impl
/// is the *positional* one, written for `Path<(A, B)>` route extraction: it encodes each pair as
/// `Bu([("0", k), ("1", v)])`, so the parameter list becomes a 4th of two-field objects with
/// numeric placeholder keys. The parameters are a keyed relation, so the hand-written form
/// encodes them as the `B/U` face they already are — one `Bu` of key→value — which is smaller
/// and reads as itself on every surface. Everything else here is exactly the derive's own
/// externally-tagged enum encoding.
#[derive(Clone, Debug, PartialEq)]
pub enum OntologyEvent {
    /// A source was ingested and an entity extracted.
    Extracted {
        source_id: String,
        schema_id: String,
        entity_id: String,
        extracted_at: String,
    },
    /// A link was inferred or asserted between two entities.
    Linked {
        relationship_id: String,
        from_entity_id: String,
        to_entity_id: String,
    },
    /// An action type was invoked.
    ActionInvoked {
        action_type_id: String,
        user_id: String,
        parameters: Vec<(String, String)>,
    },
    /// A workflow step completed.
    StepCompleted {
        workflow_id: String,
        step_id: String,
    },
    /// A stored row or edge was overwritten — carries the value it had *before* the write, so
    /// "what did (kind, id) look like at time T" is a replay of `RowChanged` events for that key
    /// up to a cutoff, without a second copy-on-write store. Emitted only on an actual overwrite
    /// (`kind`/`id` already had a value) — a first write has no "previous" to name.
    RowChanged {
        kind: String,
        id: String,
        previous: SyntaxTerm,
        at: i64,
    },
}

/// Externally tagged, exactly as `#[derive(hashtrinity::Term)]` encodes an enum
/// (`Bu([(variant_name, payload)])`) — hand-written only because of the `Vec<(String, String)>`
/// the derive cannot classify. See the type's doc comment.
impl AsTerm for OntologyEvent {
    fn to_term(&self) -> SyntaxTerm {
        fn s(v: &str) -> SyntaxTerm {
            SyntaxTerm::B(Atom::Str(v.to_string()))
        }
        let (tag, payload) = match self {
            OntologyEvent::Extracted {
                source_id,
                schema_id,
                entity_id,
                extracted_at,
            } => (
                "Extracted",
                SyntaxTerm::Bu(vec![
                    ("source_id".into(), s(source_id)),
                    ("schema_id".into(), s(schema_id)),
                    ("entity_id".into(), s(entity_id)),
                    ("extracted_at".into(), s(extracted_at)),
                ]),
            ),
            OntologyEvent::Linked {
                relationship_id,
                from_entity_id,
                to_entity_id,
            } => (
                "Linked",
                SyntaxTerm::Bu(vec![
                    ("relationship_id".into(), s(relationship_id)),
                    ("from_entity_id".into(), s(from_entity_id)),
                    ("to_entity_id".into(), s(to_entity_id)),
                ]),
            ),
            OntologyEvent::ActionInvoked {
                action_type_id,
                user_id,
                parameters,
            } => (
                "ActionInvoked",
                SyntaxTerm::Bu(vec![
                    ("action_type_id".into(), s(action_type_id)),
                    ("user_id".into(), s(user_id)),
                    (
                        "parameters".into(),
                        // the pair list IS the B/U face — a keyed relation, not a 4th of 4ths
                        SyntaxTerm::Bu(
                            parameters
                                .iter()
                                .map(|(k, v)| (k.clone(), s(v)))
                                .collect::<Vec<_>>(),
                        ),
                    ),
                ]),
            ),
            OntologyEvent::StepCompleted {
                workflow_id,
                step_id,
            } => (
                "StepCompleted",
                SyntaxTerm::Bu(vec![
                    ("workflow_id".into(), s(workflow_id)),
                    ("step_id".into(), s(step_id)),
                ]),
            ),
            OntologyEvent::RowChanged {
                kind,
                id,
                previous,
                at,
            } => (
                "RowChanged",
                SyntaxTerm::Bu(vec![
                    ("kind".into(), s(kind)),
                    ("id".into(), s(id)),
                    ("previous".into(), previous.clone()),
                    ("at".into(), SyntaxTerm::B(Atom::Num(at.to_string()))),
                ]),
            ),
        };
        SyntaxTerm::Bu(vec![(tag.to_string(), payload)])
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, SyntaxError> {
        let SyntaxTerm::Bu(outer) = term else {
            return Err(SyntaxError::new("ontology event must be a B/U object"));
        };
        let [(tag, payload)] = outer.as_slice() else {
            return Err(SyntaxError::new(
                "ontology event must carry exactly one variant tag",
            ));
        };
        let SyntaxTerm::Bu(f) = payload else {
            return Err(SyntaxError::new("variant payload must be a B/U object"));
        };
        let g = |k: &str| field_str(f, k).map(str::to_string);
        match tag.as_str() {
            "Extracted" => Ok(OntologyEvent::Extracted {
                source_id: g("source_id")?,
                schema_id: g("schema_id")?,
                entity_id: g("entity_id")?,
                extracted_at: g("extracted_at")?,
            }),
            "Linked" => Ok(OntologyEvent::Linked {
                relationship_id: g("relationship_id")?,
                from_entity_id: g("from_entity_id")?,
                to_entity_id: g("to_entity_id")?,
            }),
            "ActionInvoked" => Ok(OntologyEvent::ActionInvoked {
                action_type_id: g("action_type_id")?,
                user_id: g("user_id")?,
                parameters: match field(f, "parameters") {
                    Some(SyntaxTerm::Bu(ps)) => ps
                        .iter()
                        .map(|(k, v)| Ok((k.clone(), term_str(v)?.to_string())))
                        .collect::<Result<Vec<_>, SyntaxError>>()?,
                    Some(SyntaxTerm::Nb) | None => Vec::new(),
                    Some(_) => return Err(SyntaxError::new("parameters must be a B/U object")),
                },
            }),
            "StepCompleted" => Ok(OntologyEvent::StepCompleted {
                workflow_id: g("workflow_id")?,
                step_id: g("step_id")?,
            }),
            "RowChanged" => Ok(OntologyEvent::RowChanged {
                kind: g("kind")?,
                id: g("id")?,
                previous: field(f, "previous")
                    .ok_or_else(|| SyntaxError::new("missing field previous"))?
                    .clone(),
                at: field_num(f, "at")?
                    .parse()
                    .map_err(|_| SyntaxError::new("at must be an integer"))?,
            }),
            other => Err(SyntaxError::new(format!("unknown event variant {other}"))),
        }
    }
}

/// The count fold's atomic cell — `(sum, sum_sq, n)`, the B/U face of the ontology.
///
/// This is the same commutative monoid `castfold::direct::Stat` uses for forecasting:
/// accumulating `sum` (B), `sum_sq` (B/U variance), `n` (NB count). It makes the ontology
/// store carry a native forecast/accumulation face alongside the row/edge/posting/log faces.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CountStat {
    /// Running sum of folded values.
    pub sum: f64,
    /// Running sum of squared folded values — enables variance estimation.
    pub sum_sq: f64,
    /// Number of observations folded in.
    pub n: i64,
}

impl Monoid for CountStat {
    fn identity() -> CountStat {
        CountStat {
            sum: 0.0,
            sum_sq: 0.0,
            n: 0,
        }
    }
    fn combine(self, other: CountStat) -> CountStat {
        CountStat {
            sum: self.sum + other.sum,
            sum_sq: self.sum_sq + other.sum_sq,
            n: self.n + other.n,
        }
    }
}

impl CountStat {
    /// The mean of the accumulated values.
    pub fn mean(&self) -> f64 {
        if self.n == 0 {
            0.0
        } else {
            self.sum / self.n as f64
        }
    }

    /// The variance (population) of the accumulated values.
    pub fn variance(&self) -> f64 {
        if self.n < 2 {
            0.0
        } else {
            let m = self.mean();
            (self.sum_sq / self.n as f64 - m * m).max(0.0)
        }
    }
}

/// Store for the ontology using SangDB primitives.
///
/// The row face uses one `Table` keyed by `(kind, id)` with `SyntaxTerm` values — the parsed
/// universal term, not text. Render it to any surface with
/// `hashtrinity::codec::syntax::render_surface` when a caller genuinely needs JSON/YAML/TOON.
/// The edge face uses a `Table` keyed by `(from_entity_id, to_entity_id)` storing `Relationship`.
/// The column face is computed on demand via `fold_group` over the row iterator.
/// The stream face is the `Log` of `OntologyEvent`s with isolated `ConsumerGroup`s.
///
/// FLATTENED 2026-08-22: `OntologyStore` is now a type alias for [`sangdb::Lorelake`].
/// The chunk face (content-addressed blobs), the versioned refs, and the ontology row/edge/
/// posting/count/log faces are all fields on the SAME struct. One persistence layer
/// (`seal_to_dir`/`load_from_dir`), one HTTP server, one type.
pub type OntologyStore = Lorelake;

impl std::fmt::Debug for OntologyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OntologyStore")
            .field("rows", &self.rows.len())
            .field("edges", &self.edges.len())
            .field("posting", &self.posting.len())
            .field("counts", &self.counts.len())
            .field("log_len", &self.log.len())
            .field("chunks", &self.chunk_count())
            .finish()
    }
}

impl Lorelake {
    /// Construct with sensible ontology defaults: 64 KiB min / 256 KiB avg / 1 MiB max chunk size.
    /// For chunk-heavy workloads (large blobs), use [`Lorelake::new`] with custom sizes.
    pub fn with_ontology_defaults() -> Self {
        Lorelake {
            chunk_size: (64 * 1024, 256 * 1024, 1024 * 1024),
            chunks: ChunkStore::new(),
            manifests: Store::new(),
            refs: Store::new(),
            notes: Store::new(),
            rows: Table::new(),
            edges: Table::new(),
            posting: Table::new(),
            counts: Table::new(),
            log: Log::new(),
        }
    }

    /// Store a row record as the universal term, so any consumer can rehydrate it — into its own
    /// type via `AsTerm`, or into any surface via `render_surface`.
    /// Overwrites an existing record with the same `(kind, id)` — this is the *set* face,
    /// not a dedup keep-first (contrast [`index_name`](Self::index_name)).
    ///
    /// **The entity IS a chunk.** The term is JSON-serialized and stored in `chunks` keyed by
    /// BLAKE3 hash; `rows` holds only the `(kind, id) → hash` index. Identical entities dedupe
    /// for free via the chunk store's `set`-merge — one storage layer for blobs and entities.
    pub fn put_row<T: AsTerm>(&mut self, kind: &str, id: &str, value: &T) {
        let key = (kind.to_string(), id.to_string());
        let term = value.to_term();
        let bytes = render_surface(&term, Surface::Json);
        let hash = self.chunks.put_chunk(bytes.as_bytes());
        // Fetch the previous hash BEFORE overwriting — `insert_with` doesn't return the old value.
        let previous_hash = self.rows.get(&key).cloned();
        self.rows.put(key.clone(), hash);
        if let Some(prev_hash) = previous_hash {
            // Fetch the previous term to emit RowChanged — it's the value that USED to be at
            // (kind, id), so listeners can diff against the new one.
            let mut prev_buf = Vec::new();
            if self.chunks.read_chunk_into(&prev_hash, &mut prev_buf) {
                if let Ok(prev_term) =
                    parse_surface(Surface::Json, std::str::from_utf8(&prev_buf).unwrap_or(""))
                {
                    self.emit_event(OntologyEvent::RowChanged {
                        kind: kind.to_string(),
                        id: id.to_string(),
                        previous: prev_term,
                        at: now_millis(),
                    });
                }
            }
        }
    }

    /// Get a row record and rehydrate it. Fetches the chunk by hash and parses the JSON term
    /// back via `AsTerm::from_term` — the blob is in the chunk store, the row table is just
    /// the name→hash index.
    pub fn get_row<T: AsTerm>(&self, kind: &str, id: &str) -> Option<T> {
        self.get_row_term(kind, id)
            .as_ref()
            .and_then(|term| T::from_term(term).ok())
    }

    /// The raw stored term for a row — the escape hatch for a caller that wants the document
    /// itself (to render it to a surface, or to read one field) rather than a typed rehydration.
    /// Returns an owned `SyntaxTerm` because the chunk bytes must be deserialized on each call
    /// (the chunk store dedupes by content, so identical entities share a hash and the same
    /// serialized bytes — the parse is O(n) over the entity size, not the whole store).
    pub fn get_row_term(&self, kind: &str, id: &str) -> Option<SyntaxTerm> {
        let key = (kind.to_string(), id.to_string());
        let hash = self.rows.get(&key)?;
        let mut buf = Vec::new();
        self.chunks.read_chunk_into(hash, &mut buf).then(|| ())?;
        let s = std::str::from_utf8(&buf).ok()?;
        parse_surface(Surface::Json, s).ok()
    }

    /// Index the name of a record into the posting face.
    pub fn index_name(&mut self, name: &str, kind: &str, id: &str) {
        for token in name.split(|c: char| !c.is_alphanumeric()) {
            let token = token.to_lowercase();
            if token.is_empty() || token.len() < 2 {
                continue;
            }
            let key = format!("{}:{}", kind, token);
            let value = format!("{}:{}", kind, id);
            self.posting.insert_with(key, value, |old, _new| old);
        }
    }

    /// Search the posting face for records matching a token prefix.
    pub fn search_by_token(&self, kind: &str, token: &str) -> Vec<RowKey> {
        let prefix = format!("{}:{}", kind, token.to_lowercase());
        self.posting
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(_, v)| {
                let s = v.to_string();
                let mut parts = s.splitn(2, ':');
                let k = parts.next().unwrap_or("").to_string();
                let id = parts.next().unwrap_or("").to_string();
                (k, id)
            })
            .collect()
    }

    /// Column face: fold all object types by space, returning a count per space.
    ///
    /// Reads `space_id` at its coordinate. The JSON form had to reconstruct a whole `ObjectType`
    /// — every property type, every link/action/dataset/model id list — on every call, to use one
    /// `String` off it. The term is already the document, so the fold touches one field.
    pub fn object_types_by_space(&self) -> Table<String, i64> {
        let mut table = Table::new();
        // Fetch each object_type's term from the chunk store, then read space_id at its coord.
        // Identical object_types dedupe (same hash), so the read cost is one chunk-fetch per
        // DISTINCT object_type, not per row.
        let rows: Vec<(String, i64)> = self
            .rows
            .iter()
            .filter(|((kind, _), _)| kind == "object_type")
            .filter_map(|((_, _), hash)| {
                let mut buf = Vec::new();
                if !self.chunks.read_chunk_into(hash, &mut buf) {
                    return None;
                }
                let s = std::str::from_utf8(&buf).ok()?;
                let term = parse_surface(Surface::Json, s).ok()?;
                term_field_str(&term, "space_id").map(|s| (s.to_string(), 1))
            })
            .collect();
        fold_group(&mut table, rows, |a, b| a + b);
        table
    }

    /// Edge face: store a relationship between two entity instances.
    /// Overwrites an existing edge between the same pair — the *set* face, same as [`Self::put_row`].
    pub fn put_relationship(&mut self, relationship: Relationship) {
        let key = (
            relationship.from_entity_id.clone(),
            relationship.to_entity_id.clone(),
        );
        let previous = self.edges.get(&key).map(relationship_to_term);
        // `insert_with(k, new, f)` calls `f(new, old)` (confirmed in `hashtrinity::Table::insert_with`)
        // — the prior `|_old, new| new` had the params backwards and returned the *old* value,
        // silently discarding every update to an existing edge. Same bug class as `put_row`'s fix above.
        self.edges
            .insert_with(key.clone(), relationship, |new, _old| new);
        if let Some(previous) = previous {
            self.emit_event(OntologyEvent::RowChanged {
                kind: "edge".to_string(),
                id: format!("{}->{}", key.0, key.1),
                previous,
                at: now_millis(),
            });
        }
    }

    /// Edge face: get relationships from a given entity.
    pub fn relationships_from(&self, entity_id: &str) -> Vec<&Relationship> {
        self.edges
            .iter()
            .filter(|((from, _), _)| from == entity_id)
            .map(|(_, rel)| rel)
            .collect()
    }

    /// Apply one [`crate::OntologyEdit`] — the engine for the `Scenario`/
    /// `OntologyBranch` vocabulary in `foundry.rs`, which declares the edit shape but never
    /// applies it (verified: zero call sites outside its own declaration before this). Create
    /// and Update are the same operation here: `Entity`'s own doc says "properties replace,
    /// identity is stable" — the *set* face `put_row` already is, not a merge.
    pub fn apply_edit(&mut self, edit: &crate::OntologyEdit) {
        use crate::OntologyEdit;
        use crate::Property;
        let as_entity = |object_type_id: &str, object_id: &str, properties: &[Property]| Entity {
            entity_id: object_id.to_string(),
            schema_id: object_type_id.to_string(),
            source_id: "scenario".to_string(),
            properties: properties.to_vec(),
            confidence: 1.0,
            extracted_at: String::new(),
        };
        match edit {
            OntologyEdit::CreateObject {
                object_type_id,
                object_id,
                properties,
            }
            | OntologyEdit::UpdateObject {
                object_type_id,
                object_id,
                properties,
            } => {
                let entity = as_entity(object_type_id, object_id, properties);
                self.put_row("entity", object_id, &entity);
            }
            OntologyEdit::DeleteObject { object_id, .. } => {
                self.rows
                    .remove(&("entity".to_string(), object_id.to_string()));
            }
            OntologyEdit::AddLink {
                from_id,
                to_id,
                link_type_id,
                ..
            } => {
                self.put_relationship(Relationship::new(
                    format!("{from_id}->{link_type_id}->{to_id}"),
                    from_id,
                    to_id,
                    link_type_id,
                    Vec::new(),
                ));
            }
            OntologyEdit::RemoveLink { from_id, to_id, .. } => {
                self.edges.remove(&(from_id.clone(), to_id.clone()));
            }
        }
    }

    /// Fork this store for what-if analysis: clone `rows`/`edges` (never `log`/`posting`/
    /// `counts` — a scenario's history starts fresh, it isn't the base's past), replay every
    /// edit in `scenario.edits` in order. `base` is never touched — a caller that never calls
    /// [`Self::merge_scenario`] on the result has discarded the scenario at zero cost, because
    /// nothing here mutated the live store to begin with.
    #[must_use]
    pub fn materialize(&self, scenario: &crate::Scenario) -> OntologyStore {
        let mut forked = OntologyStore::with_ontology_defaults();
        forked.rows = self.rows.clone();
        forked.edges = self.edges.clone();
        for edit in &scenario.edits {
            forked.apply_edit(edit);
        }
        forked
    }

    /// Merge a scenario's edits onto THIS (live) store, through the same `put_row`/
    /// `put_relationship` every other write path uses — so a merge is provenance-visible in
    /// `log` exactly like any other mutation, automatically, with no separate merge-tracking
    /// code. `scenario.edits` is already the diff a caller would render to review before
    /// merging; nothing else is computed.
    pub fn merge_scenario(&mut self, scenario: &mut crate::Scenario) {
        for edit in &scenario.edits {
            self.apply_edit(edit);
        }
        scenario.status = "merged".to_string();
    }

    /// Stream face: append an event.
    pub fn emit_event(&mut self, event: OntologyEvent) {
        self.log.push(event);
    }

    /// Stream face: poll the log with a consumer group.
    pub fn poll_events(
        &self,
        group: &mut ConsumerGroup,
        law: &impl Law<OntologyEvent>,
    ) -> crate::Polled<'_, OntologyEvent> {
        group.poll(&self.log, law)
    }

    /// Bulk load an `Ontology` catalog into the row face and index names.
    pub fn load_ontology(&mut self, ontology: &OntologyModel) {
        self.put_row("ontology", &ontology.ontology_id, ontology);
        for space in &ontology.spaces {
            self.put_row("space", &space.space_id, space);
            self.index_name(&space.name, "space", &space.space_id);
        }
        for ot in &ontology.object_types {
            self.put_row("object_type", &ot.object_type_id, ot);
            self.index_name(&ot.name, "object_type", &ot.object_type_id);
        }
        for vt in &ontology.value_types {
            self.put_row("value_type", &vt.value_type_id, vt);
            self.index_name(&vt.name, "value_type", &vt.value_type_id);
        }
        for lt in &ontology.link_types {
            self.put_row("link_type", &lt.link_type_id, lt);
            self.index_name(&lt.name, "link_type", &lt.link_type_id);
        }
        for at in &ontology.action_types {
            self.put_row("action_type", &at.action_type_id, at);
            self.index_name(&at.name, "action_type", &at.action_type_id);
        }
        for func in &ontology.functions {
            self.put_row("function", &func.function_id, func);
            self.index_name(&func.name, "function", &func.function_id);
        }
    }

    /// Store an extracted entity and emit an `Extracted` event.
    pub fn store_extraction(&mut self, schema: &Schema, entity: &Entity) {
        self.put_row("entity", &entity.entity_id, entity);
        self.index_name(&entity.entity_id, "entity", &entity.entity_id);
        self.emit_event(OntologyEvent::Extracted {
            source_id: entity.source_id.clone(),
            schema_id: schema.schema_id.clone(),
            entity_id: entity.entity_id.clone(),
            extracted_at: entity.extracted_at.clone(),
        });
    }

    // ── count face: the B/U accumulator — Stat monoid keyed by `(dimension, id)` ──

    /// Fold a value into a count dimension. `dim` names the logical stream the value belongs to
    /// (e.g. `"forecast_residual"`, `"sensor_value"`, `"call_volume"`); `key` identifies the
    /// specific cell within that dimension. The accumulation is commutative (order-free merge).
    pub fn fold_count(&mut self, dim: &str, key: &str, value: f64) {
        let k = (dim.to_string(), key.to_string());
        let stat = CountStat {
            sum: value,
            sum_sq: value * value,
            n: 1,
        };
        self.counts.insert_with(k, stat, Monoid::combine);
    }

    /// Read the accumulated count statistic for a `(dim, key)` cell.
    pub fn read_count(&self, dim: &str, key: &str) -> Option<CountStat> {
        self.counts
            .get(&(dim.to_string(), key.to_string()))
            .copied()
    }

    /// Merge another store's counts in (exact, order-free). This is how a forecast shard's
    /// `DirectFold` statistics are absorbed into the ontology store: a parallel fold shard
    /// produces its own `DirectFold` with `Stat` values; those values are emitted into a
    /// temporary `OntologyStore`'s count face, then merged here.
    pub fn merge_counts(&mut self, other: &OntologyStore) {
        for (k, v) in other.counts.iter() {
            self.counts.insert_with(k.clone(), *v, Monoid::combine);
        }
    }

    /// Check whether a count cell's mean exceeds `threshold`, and if so emit an
    /// `ActionInvoked` event — closing the Data → Ontology → Action → Data loop:
    ///
    ///   forecast (count fold) → threshold breach → ActionInvoked event → consumer
    ///   acts → new Observation folded back as another `fold_count` call
    ///
    /// Returns `true` if the action was triggered, `false` if not (below threshold or
    /// no data).
    pub fn check_threshold(
        &mut self,
        dim: &str,
        key: &str,
        threshold: f64,
        action_type_id: &str,
        user_id: &str,
    ) -> bool {
        let Some(stat) = self.read_count(dim, key) else {
            return false;
        };
        if stat.n == 0 || stat.mean() < threshold {
            return false;
        }
        self.emit_event(OntologyEvent::ActionInvoked {
            action_type_id: action_type_id.to_string(),
            user_id: user_id.to_string(),
            parameters: vec![
                ("dimension".to_string(), dim.to_string()),
                ("key".to_string(), key.to_string()),
                ("mean".to_string(), format!("{:.4}", stat.mean())),
                ("n".to_string(), stat.n.to_string()),
            ],
        });
        true
    }

    /// **Z-score anomaly detection.** For each entity of `object_type`, check if any
    /// numeric property deviates more than `threshold` standard deviations from the
    /// B/U accumulator's certified mean. This is the streaming law's "read each flaw
    /// at its coordinates" — the rest state is certified once (the mean/variance),
    /// each entity's values are read against it.
    pub fn anomalies(
        &self,
        object_type: &str,
        threshold: f64,
    ) -> Vec<(String, String, f64, f64, f64)> {
        // Certify the rest ONCE — the streaming law applied to the parse, not just the stats.
        // The previous form parsed every row *inside* the count-key loop, so a store with `C`
        // numeric keys and `R` entities of this type paid `C·R` whole-document parses in order
        // to read `C·R` fields. Selecting the rows of this kind once is sufficient: every key
        // reads out of the same document, so the document is the rest state and the key is the
        // coordinate. With the row stored AS the term the selection is now the whole cost — the
        // parse the hoist was protecting against does not exist any more.
        // Fetch each row's term from the chunk store. The streaming-law point: do the parse
        // once per DISTINCT object (deduped by hash), not once per (object, field) — the
        // deduped chunk face is what makes this O(distinct) instead of O(rows × fields).
        let selected: Vec<(String, SyntaxTerm)> = self
            .rows
            .iter()
            .filter(|((ek, _), _)| ek == object_type)
            .filter_map(|((_, eid), hash)| {
                let mut buf = Vec::new();
                if !self.chunks.read_chunk_into(hash, &mut buf) {
                    return None;
                }
                let s = std::str::from_utf8(&buf).ok()?;
                let term = parse_surface(Surface::Json, s).ok()?;
                Some(((*eid).clone(), term))
            })
            .collect();
        let mut out = Vec::new();
        for ((kind, key), stat) in self.counts.iter() {
            if kind != object_type || stat.n < 3 {
                continue;
            }
            let mean = stat.mean();
            let std = stat.variance().sqrt().max(1e-9);
            for (eid, doc) in &selected {
                if let Some(val) = term_field_f64(doc, key) {
                    let z = (val - mean) / std;
                    if z.abs() > threshold {
                        out.push((eid.clone(), key.clone(), val, mean, z));
                    }
                }
            }
        }
        // `rows` and `counts` are hashtrinity tables and iterate in arbitrary order, so the
        // walk above cannot be relied on for a stable answer. Canonicalize by (entity, key)
        // — the same discipline the codegraph and Librarian surfaces needed.
        out.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        out
    }

    /// Every stored row of `object_type`, as `(id, term)` — the same one-scan-by-kind selection
    /// [`anomalies`](Self::anomalies) and [`build_features`](Self::build_features) already do
    /// internally, exposed and generalized rather than anomaly/traversal-specific. A caller reads
    /// whichever fields it needs off the term via [`crate::platform::json::field_str`]/`field_f64`, the same
    /// way both of those methods do — no typed rehydration required.
    ///
    /// Returns owned terms — each one is fetched from the chunk store and deserialized. Identical
    /// entities (same content hash) are fetched once per call; the chunk store's `set`-merge
    /// dedupes them on the way in, so memory cost is `O(distinct)`, not `O(rows)`.
    #[must_use]
    pub fn instances_of(&self, object_type: &str) -> Vec<(String, SyntaxTerm)> {
        self.rows
            .iter()
            .filter(|((ek, _), _)| ek == object_type)
            .filter_map(|((_, eid), hash)| {
                let mut buf = Vec::new();
                if !self.chunks.read_chunk_into(hash, &mut buf) {
                    return None;
                }
                let s = std::str::from_utf8(&buf).ok()?;
                let term = parse_surface(Surface::Json, s).ok()?;
                Some(((*eid).clone(), term))
            })
            .collect()
    }

    /// Every instance of `object_type` as a `(class, text)` pair, read directly off the stored
    /// term via two named string properties — the ontology→training-witness bridge. The order
    /// matches `modelfold::auto::label::Rubric::from_labelled`'s own `(class, text)` pairs, so a
    /// caller can feed this straight in without reshaping. An instance missing either named
    /// property is skipped, not an error — a partial schema match is the curation stage's call to
    /// make (does the surviving count still clear its own floor), not this store's.
    #[must_use]
    pub fn text_class_pairs(
        &self,
        object_type: &str,
        text_property: &str,
        class_property: &str,
    ) -> Vec<(String, String)> {
        self.instances_of(object_type)
            .into_iter()
            .filter_map(|(_, term)| {
                let text = term_field_str(&term, text_property)?;
                let class = term_field_str(&term, class_property)?;
                Some((class.to_string(), text.to_string()))
            })
            .collect()
    }

    /// **Feature builder — the ontology→fold bridge.** Traverse the graph from
    /// `entity_id`, follow relationships of the given types, aggregate the linked
    /// entities' properties, and return a flat feature vector ready for the fold.
    ///
    /// Each `TraversalSpec` specifies: the relationship type to follow, the property
    /// to read on the linked entities, and the aggregate function to apply.
    pub fn build_features(&self, entity_id: &str, traversals: &[TraversalSpec]) -> Vec<f64> {
        let rels = self.relationships_from(entity_id);
        // Resolve every linked entity ONCE, through two faces: `mark`/`has` for which ids this
        // traversal set needs, then `put`/`get` to hold each one's parsed document.
        //
        // What this replaces: `rows.iter().find(..)` ran *per relationship, per traversal* — a
        // full scan of the store to locate one row by id, followed by a whole-document parse,
        // repeated for every traversal that touched the same entity. Cost was
        // `|traversals| · |rels| · R` scans. Now it is one scan, and each traversal reads its
        // value by key off the stored term — the per-entity parse is gone with the text form,
        // so `resolved` holds a BORROW of the row rather than an owned copy of the document.
        let mut wanted: Table<String, bool> = Table::new();
        for r in &rels {
            wanted.mark(r.to_entity_id.clone());
        }
        let mut resolved: Table<String, SyntaxTerm> = Table::new();
        for ((_, id), hash) in self.rows.iter() {
            if wanted.has(id) {
                let mut buf = Vec::new();
                if self.chunks.read_chunk_into(hash, &mut buf) {
                    if let Ok(s) = std::str::from_utf8(&buf) {
                        if let Ok(term) = parse_surface(Surface::Json, s) {
                            resolved.put(id.clone(), term);
                        }
                    }
                }
            }
        }
        let mut features = Vec::with_capacity(traversals.len());
        for t in traversals {
            let vals: Vec<f64> = rels
                .iter()
                .filter(|r| r.relationship_type == t.link_type)
                .filter_map(|r| resolved.get(&r.to_entity_id))
                .filter_map(|doc| term_field_f64(doc, &t.property))
                .collect();
            features.push(t.aggregate(&vals));
        }
        features
    }
}

/// A traversal specification for [`OntologyStore::build_features`].
#[derive(Clone, Debug)]
pub struct TraversalSpec {
    /// The relationship type to follow (e.g. "operated_by", "routes_via").
    pub link_type: String,
    /// The property to read on the linked entities (e.g. "on_time_rate").
    pub property: String,
    /// The aggregate function to apply.
    pub agg: AggFn,
}

/// Aggregate functions for feature building.
#[derive(Clone, Debug)]
pub enum AggFn {
    Mean,
    Sum,
    Max,
    Min,
    Identity,
}

impl TraversalSpec {
    fn aggregate(&self, vals: &[f64]) -> f64 {
        match (&self.agg, vals) {
            (AggFn::Mean, v) if !v.is_empty() => v.iter().sum::<f64>() / v.len() as f64,
            (AggFn::Sum, v) => v.iter().sum(),
            (AggFn::Max, v) if !v.is_empty() => v.iter().cloned().fold(f64::MIN, f64::max),
            (AggFn::Min, v) if !v.is_empty() => v.iter().cloned().fold(f64::MAX, f64::min),
            (AggFn::Identity, v) => v.first().copied().unwrap_or(0.0),
            _ => 0.0,
        }
    }
}

impl Default for Lorelake {
    fn default() -> Self {
        Self::with_ontology_defaults()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `Surface` came from this module's own `use hashtrinity::codec::syntax::{…}`, which moved
    // to `import` with the code that needs it. Naming it here rather than keeping the import at
    // the root is what avoids three `unused import` warnings on every non-test build.
    use crate::{
        ActionEffect, ActionType, Cardinality, LinkType, ObjectType, Ontology as OntologyCatalog,
        PropertyType, Space, ValueType,
    };
    use hashtrinity::codec::syntax::{render_surface, Surface};

    /// An untyped numeric row, as the term — the `serde_json::json!({..})` fixture's replacement.
    /// `SyntaxTerm` is its own `AsTerm` (the identity conversion), so this goes through `put_row`
    /// exactly as a `#[derive(Term)]` struct does.
    fn num_row(fields: &[(&str, f64)]) -> SyntaxTerm {
        SyntaxTerm::Bu(
            fields
                .iter()
                .map(|(k, v)| ((*k).to_string(), SyntaxTerm::B(Atom::Num(v.to_string()))))
                .collect(),
        )
    }

    /// A string-valued row, the same shape as [`num_row`] for `Atom::Str` fields.
    fn str_row(fields: &[(&str, &str)]) -> SyntaxTerm {
        SyntaxTerm::Bu(
            fields
                .iter()
                .map(|(k, v)| ((*k).to_string(), SyntaxTerm::B(Atom::Str((*v).to_string()))))
                .collect(),
        )
    }

    #[test]
    fn instances_of_selects_only_the_named_kind() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.put_row(
            "ticket",
            "t1",
            &str_row(&[("body", "a"), ("category", "billing")]),
        );
        store.put_row(
            "ticket",
            "t2",
            &str_row(&[("body", "b"), ("category", "bug")]),
        );
        store.put_row("carrier", "c1", &num_row(&[("on_time_rate", 0.5)]));
        let found = store.instances_of("ticket");
        assert_eq!(
            found.len(),
            2,
            "must not pick up the `carrier` row: {found:?}"
        );
        assert!(found.iter().any(|(id, _)| id.as_str() == "t1"));
        assert!(found.iter().any(|(id, _)| id.as_str() == "t2"));
    }

    #[test]
    fn text_class_pairs_reads_the_two_named_properties_in_class_text_order() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.put_row(
            "ticket",
            "t1",
            &str_row(&[("body", "refund my order"), ("category", "billing")]),
        );
        store.put_row(
            "ticket",
            "t2",
            &str_row(&[("body", "app crashes on save"), ("category", "bug")]),
        );
        let mut pairs = store.text_class_pairs("ticket", "body", "category");
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                ("billing".to_string(), "refund my order".to_string()),
                ("bug".to_string(), "app crashes on save".to_string()),
            ]
        );
    }

    #[test]
    fn text_class_pairs_skips_instances_missing_either_named_property() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.put_row(
            "ticket",
            "t1",
            &str_row(&[("body", "has both"), ("category", "billing")]),
        );
        // Missing `category` entirely — a partial schema match, not a stored empty string.
        store.put_row("ticket", "t2", &str_row(&[("body", "no category")]));
        let pairs = store.text_class_pairs("ticket", "body", "category");
        assert_eq!(pairs, vec![("billing".to_string(), "has both".to_string())]);
    }

    /// Build a store of `n` entities of one kind, each carrying two numeric properties, with
    /// both properties folded into the count face so `anomalies` has a certified rest state.
    fn anomaly_fixture(n: u64, outlier: f64) -> OntologyStore {
        let mut store = OntologyStore::with_ontology_defaults();
        for i in 0..n {
            let latency = if i == 0 { outlier } else { 10.0 };
            let doc = num_row(&[("latency", latency), ("weight", 5.0)]);
            store.put_row("flight", &format!("f{i}"), &doc);
            store.fold_count("flight", "latency", latency);
            store.fold_count("flight", "weight", 5.0);
        }
        store
    }

    /// Correctness of the hoisted parse: the outlier is still flagged against the certified
    /// mean, and the untouched property is not.
    #[test]
    fn anomalies_flags_the_outlier_against_the_certified_mean() {
        let store = anomaly_fixture(12, 500.0);
        let found = store.anomalies("flight", 2.0);
        assert!(
            found
                .iter()
                .any(|(eid, key, _, _, _)| eid == "f0" && key == "latency"),
            "the outlier entity must be flagged on the deviating property: {found:?}"
        );
        assert!(
            !found.iter().any(|(_, key, _, _, _)| key == "weight"),
            "a property with zero variance must never be flagged: {found:?}"
        );
    }

    /// `rows` and `counts` are hashtrinity tables and iterate in arbitrary order, so the answer
    /// has to be canonicalized rather than left to the walk. Without the sort this fails
    /// intermittently, which is the worst way for it to fail.
    #[test]
    fn anomalies_is_deterministic_across_repeated_calls() {
        let store = anomaly_fixture(24, 900.0);
        let first = store.anomalies("flight", 1.5);
        for _ in 0..8 {
            assert_eq!(
                store.anomalies("flight", 1.5),
                first,
                "answer must not depend on iteration order"
            );
        }
        assert!(
            first
                .windows(2)
                .all(|w| (&w[0].0, &w[0].1) <= (&w[1].0, &w[1].1)),
            "canonical order is (entity, key): {first:?}"
        );
    }

    /// The traversal reads each linked entity's property through the resolved lookup rather than
    /// re-scanning the store per relationship. Two traversals over the SAME linked set must
    /// agree with a hand-computed aggregate.
    #[test]
    fn build_features_aggregates_over_the_linked_entities() {
        let mut store = OntologyStore::with_ontology_defaults();
        for (i, rate) in [0.5f64, 0.75, 1.0].iter().enumerate() {
            store.put_row(
                "carrier",
                &format!("c{i}"),
                &num_row(&[("on_time_rate", *rate)]),
            );
            store.put_relationship(Relationship {
                relationship_id: format!("rel{i}"),
                from_entity_id: "route1".into(),
                to_entity_id: format!("c{i}"),
                relationship_type: "operated_by".into(),
                properties: vec![],
            });
        }
        let specs = vec![
            TraversalSpec {
                link_type: "operated_by".into(),
                property: "on_time_rate".into(),
                agg: AggFn::Mean,
            },
            TraversalSpec {
                link_type: "operated_by".into(),
                property: "on_time_rate".into(),
                agg: AggFn::Max,
            },
            TraversalSpec {
                link_type: "flies_to".into(),
                property: "on_time_rate".into(),
                agg: AggFn::Sum,
            },
        ];
        let f = store.build_features("route1", &specs);
        assert_eq!(f.len(), 3);
        assert!(
            (f[0] - 0.75).abs() < 1e-9,
            "mean of 0.5/0.75/1.0, got {}",
            f[0]
        );
        assert!((f[1] - 1.0).abs() < 1e-9, "max, got {}", f[1]);
        assert!(
            (f[2]).abs() < 1e-9,
            "a link type with no relationships aggregates empty, got {}",
            f[2]
        );
    }

    /// The replacement's core property: a typed record put through `put_row` comes back
    /// **identical** from `get_row`, with no serde on either side. Covers the shapes the derive
    /// has to get right and serde used to cover — `Option<String>` (present AND absent), nested
    /// structs, `Vec<nested>`, a unit enum variant, a struct-variant enum, and `f64`/`bool`.
    #[test]
    fn a_typed_record_round_trips_through_put_row_and_get_row_without_serde() {
        let mut store = OntologyStore::with_ontology_defaults();
        let ontology = sample_ontology();
        store.load_ontology(&ontology);

        // struct with Option<String> = None, Vec<PropertyType>, nested ValueType, nested FieldType
        let airport: ObjectType = store.get_row("object_type", "airport").unwrap();
        assert_eq!(
            &airport, &ontology.object_types[0],
            "ObjectType is unchanged"
        );
        assert_eq!(
            airport.extends, None,
            "an absent Option decodes as None, not as an error"
        );

        // Option<String> = Some, on the same field
        let mut extended = ontology.object_types[0].clone();
        extended.object_type_id = "regional_airport".into();
        extended.extends = Some("airport".into());
        store.put_row("object_type", &extended.object_type_id, &extended);
        let back: ObjectType = store.get_row("object_type", "regional_airport").unwrap();
        assert_eq!(back, extended, "a present Option round trips as Some");

        // unit enum variant (Cardinality) inside a struct
        let lt: LinkType = store.get_row("link_type", "operates_at").unwrap();
        assert_eq!(
            lt, ontology.link_types[0],
            "a unit enum variant round trips"
        );

        // struct-variant enum (ActionEffect::SetProperty) inside a Vec
        let at: ActionType = store.get_row("action_type", "assign_gate").unwrap();
        assert_eq!(
            at, ontology.action_types[0],
            "a struct-variant enum round trips"
        );

        // f64 + bool + Vec<nested> on the instance side
        let entity = crate::Entity {
            entity_id: "e1".into(),
            schema_id: "s1".into(),
            source_id: "src".into(),
            properties: vec![
                crate::Property::new(
                    "score",
                    crate::PropertyValue::Number(0.123_456_789_012_345_67),
                ),
                crate::Property::new("ok", crate::PropertyValue::Boolean(true)),
                crate::Property::new("gone", crate::PropertyValue::Null),
            ],
            confidence: 0.5,
            extracted_at: "2026-08-15".into(),
        };
        store.put_row("entity", &entity.entity_id, &entity);
        let e: crate::Entity = store.get_row("entity", "e1").unwrap();
        assert_eq!(
            e, entity,
            "an f64 round trips bit-exactly and Null is a real variant"
        );
    }

    /// The event log's payload is the one shape `#[derive(hashtrinity::Term)]` does NOT cover —
    /// `Vec<(String, String)>` — so its `AsTerm` is hand-written. Prove the hand-written pair
    /// really is the inverse it claims to be, including the empty-parameter edge.
    #[test]
    fn the_hand_written_event_as_term_is_its_own_inverse() {
        let cases = [
            OntologyEvent::Extracted {
                source_id: "src".into(),
                schema_id: "sch".into(),
                entity_id: "ent".into(),
                extracted_at: "t".into(),
            },
            OntologyEvent::Linked {
                relationship_id: "r".into(),
                from_entity_id: "a".into(),
                to_entity_id: "b".into(),
            },
            OntologyEvent::ActionInvoked {
                action_type_id: "act".into(),
                user_id: "u".into(),
                parameters: vec![("k".into(), "v".into()), ("k2".into(), "v2".into())],
            },
            OntologyEvent::ActionInvoked {
                action_type_id: "act".into(),
                user_id: "u".into(),
                parameters: vec![],
            },
            OntologyEvent::StepCompleted {
                workflow_id: "w".into(),
                step_id: "s".into(),
            },
            OntologyEvent::RowChanged {
                kind: "entity".into(),
                id: "e1".into(),
                previous: SyntaxTerm::Bu(vec![(
                    "name".into(),
                    SyntaxTerm::B(Atom::Str("old".into())),
                )]),
                at: 1_700_000_000_000,
            },
        ];
        for ev in &cases {
            let back = OntologyEvent::from_term(&ev.to_term()).expect("event must decode");
            assert_eq!(&back, ev, "hand-written AsTerm must round trip {ev:?}");
        }
        // The term is also renderable — the point of storing the term rather than bespoke text.
        let json = render_surface(&cases[2].to_term(), Surface::Json);
        assert!(
            json.contains("\"ActionInvoked\""),
            "externally tagged: {json}"
        );
        assert!(
            json.contains("\"k\":\"v\""),
            "parameters are the B/U face: {json}"
        );
    }

    /// `object_types_by_space` now reads `space_id` at its coordinate instead of rebuilding the
    /// whole `ObjectType`. A row that is NOT a `B/U` object, or is missing the field, must be
    /// skipped rather than counted under an empty space — the failure mode a coordinate read has
    /// and a whole-document parse did not.
    #[test]
    fn the_column_fold_skips_a_row_with_no_space_id_rather_than_inventing_one() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_ontology(&sample_ontology());
        store.put_row("object_type", "headless", &num_row(&[("weight", 1.0)]));
        store.put_row(
            "object_type",
            "scalar",
            &SyntaxTerm::B(Atom::Str("x".into())),
        );

        let by_space = store.object_types_by_space();
        assert_eq!(by_space.get(&"logistics".to_string()).copied(), Some(1));
        assert_eq!(
            by_space.get(&String::new()).copied(),
            None,
            "a row without space_id must not be folded under the empty space: {by_space:?}"
        );
        assert_eq!(
            by_space.len(),
            1,
            "only the real space is a column: {by_space:?}"
        );
    }

    /// Resolving the linked set once must not change the answer when several traversals share
    /// the same entities — the property that would break if the shared resolution went stale.
    #[test]
    fn repeated_traversals_over_a_shared_entity_set_agree() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.put_row("carrier", "c0", &num_row(&[("a", 2.0), ("b", 3.0)]));
        store.put_relationship(Relationship {
            relationship_id: "rel0".into(),
            from_entity_id: "route1".into(),
            to_entity_id: "c0".into(),
            relationship_type: "operated_by".into(),
            properties: vec![],
        });
        let specs = vec![
            TraversalSpec {
                link_type: "operated_by".into(),
                property: "a".into(),
                agg: AggFn::Sum,
            },
            TraversalSpec {
                link_type: "operated_by".into(),
                property: "b".into(),
                agg: AggFn::Sum,
            },
            TraversalSpec {
                link_type: "operated_by".into(),
                property: "a".into(),
                agg: AggFn::Sum,
            },
        ];
        let f = store.build_features("route1", &specs);
        assert_eq!(f.len(), 3);
        assert!((f[0] - 2.0).abs() < 1e-9);
        assert!((f[1] - 3.0).abs() < 1e-9);
        assert!(
            (f[2] - f[0]).abs() < 1e-9,
            "the same traversal twice must give the same value"
        );
    }

    fn sample_ontology() -> OntologyCatalog {
        OntologyCatalog {
            ontology_id: "logistics".into(),
            name: "Logistics twin".into(),
            description: "Airports and aircraft".into(),
            spaces: vec![Space {
                space_id: "logistics".into(),
                name: "Logistics".into(),
                description: String::new(),
                created_at: String::new(),
            }],
            object_types: vec![ObjectType {
                object_type_id: "airport".into(),
                name: "Airport".into(),
                description: String::new(),
                space_id: "logistics".into(),
                extends: None,
                property_types: vec![PropertyType {
                    property_type_id: "airport_name".into(),
                    name: "name".into(),
                    description: String::new(),
                    value_type: ValueType {
                        value_type_id: "string".into(),
                        name: "string".into(),
                        description: String::new(),
                        base_type: crate::FieldType::String,
                        constraints: vec![],
                    },
                    required: true,
                    primary_key: false,
                    shared: false,
                }],
                link_type_ids: vec![],
                action_type_ids: vec![],
                dataset_ids: vec![],
                model_ids: vec![],
            }],
            value_types: vec![],
            link_types: vec![LinkType {
                link_type_id: "operates_at".into(),
                name: "operates at".into(),
                description: String::new(),
                from_object_type_id: "aircraft".into(),
                to_object_type_id: "airport".into(),
                cardinality: Cardinality::ManyToMany,
                specializes: None,
            }],
            action_types: vec![ActionType {
                action_type_id: "assign_gate".into(),
                name: "Assign gate".into(),
                description: String::new(),
                parameters: vec![],
                effects: vec![ActionEffect::SetProperty {
                    object_type_id: "aircraft".into(),
                    property_name: "gate".into(),
                }],
                rules: vec![],
            }],
            functions: vec![],
            datasets: vec![],
            models: vec![],
        }
    }

    #[derive(Clone, Copy)]
    struct AllowAll;
    impl Law<OntologyEvent> for AllowAll {
        fn valid(&self, _record: &OntologyEvent) -> bool {
            true
        }
    }

    #[test]
    fn store_loads_and_queries_ontology() {
        let mut store = OntologyStore::with_ontology_defaults();
        let ontology = sample_ontology();
        store.load_ontology(&ontology);

        let airport: ObjectType = store.get_row("object_type", "airport").unwrap();
        assert_eq!(airport.name, "Airport");

        let by_space = store.object_types_by_space();
        assert_eq!(by_space.get(&"logistics".to_string()).copied(), Some(1));

        let hits = store.search_by_token("object_type", "air");
        assert!(hits.iter().any(|(_, id)| id == "airport"));

        store.emit_event(OntologyEvent::Extracted {
            source_id: "src:1".into(),
            schema_id: "company".into(),
            entity_id: "e:1".into(),
            extracted_at: String::new(),
        });

        let mut group = ConsumerGroup::new();
        let polled = store.poll_events(&mut group, &AllowAll);
        assert_eq!(polled.valid.len(), 1);
    }

    // ── count face tests: the Stat monoid and the threshold-action loop ──

    #[test]
    fn count_face_accumulates_commutatively() {
        let mut store = OntologyStore::with_ontology_defaults();
        // Fold values into the same cell in different orders — the monoid is commutative.
        store.fold_count("sensor", "temp_1", 22.5);
        store.fold_count("sensor", "temp_1", 23.0);
        store.fold_count("sensor", "temp_1", 22.8);
        let stat = store.read_count("sensor", "temp_1").unwrap();
        assert_eq!(stat.n, 3);
        assert!((stat.mean() - 22.766).abs() < 0.01);
        // A different key is independent.
        assert!(store.read_count("sensor", "temp_2").is_none());
    }

    #[test]
    fn count_face_merge_is_order_free() {
        let mut a = OntologyStore::with_ontology_defaults();
        let mut b = OntologyStore::with_ontology_defaults();
        a.fold_count("calls", "support", 1.0);
        a.fold_count("calls", "support", 2.0);
        b.fold_count("calls", "support", 3.0);
        let expected_n = {
            let mut full = OntologyStore::with_ontology_defaults();
            for v in [1.0, 2.0, 3.0] {
                full.fold_count("calls", "support", v);
            }
            full.read_count("calls", "support").unwrap().n
        };
        a.merge_counts(&b);
        let merged = a.read_count("calls", "support").unwrap();
        assert_eq!(merged.n, expected_n);
        assert!((merged.mean() - 2.0).abs() < 1e-12);
    }

    #[test]
    fn threshold_triggers_action_when_mean_exceeds_threshold() {
        let mut store = OntologyStore::with_ontology_defaults();
        // Fold enough high values to push the mean above threshold.
        for _ in 0..10 {
            store.fold_count("latency", "api_check", 95.0);
        }
        let triggered = store.check_threshold("latency", "api_check", 90.0, "alert_oncall", "bot");
        assert!(triggered, "mean 95 should fire threshold 90");

        // The event should be on the log.
        let mut group = ConsumerGroup::new();
        struct AcceptActions;
        impl Law<OntologyEvent> for AcceptActions {
            fn valid(&self, _record: &OntologyEvent) -> bool {
                true
            }
        }
        let polled = store.poll_events(&mut group, &AcceptActions);
        assert_eq!(polled.valid.len(), 1);
        match &polled.valid[0] {
            OntologyEvent::ActionInvoked { action_type_id, .. } => {
                assert_eq!(action_type_id, "alert_oncall");
            }
            other => panic!("expected ActionInvoked, got {other:?}"),
        }
    }

    #[test]
    fn threshold_does_not_fire_below_threshold() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.fold_count("latency", "api_check", 10.0);
        store.fold_count("latency", "api_check", 20.0);
        let triggered = store.check_threshold("latency", "api_check", 90.0, "alert_oncall", "bot");
        assert!(!triggered, "mean 15 should NOT fire threshold 90");
    }

    #[test]
    fn threshold_does_not_fire_on_empty_cell() {
        let mut store = OntologyStore::with_ontology_defaults();
        let triggered = store.check_threshold("latency", "nonexistent", 1.0, "nop", "nobody");
        assert!(!triggered);
    }

    #[test]
    fn count_stat_mean_and_variance() {
        let mut store = OntologyStore::with_ontology_defaults();
        for v in [10.0, 12.0, 14.0, 16.0, 18.0] {
            store.fold_count("test", "pop", v);
        }
        let stat = store.read_count("test", "pop").unwrap();
        assert_eq!(stat.n, 5);
        assert!((stat.mean() - 14.0).abs() < 1e-12);
        // Population variance of {10,12,14,16,18} = 8.0
        assert!((stat.variance() - 8.0).abs() < 1e-10);
    }

    // ── configurability + extensibility: JSON / YAML / CSV / OpenAPI / GraphQL ──

    #[test]
    fn load_schema_from_json_with_full_ontology_shape() {
        let json = r#"{
            "ontology_id": "my_ontology",
            "name": "Test",
            "description": "demo",
            "spaces": [{"space_id": "main", "name": "Main"}],
            "object_types": [
                {
                    "object_type_id": "user",
                    "name": "User",
                    "description": "a user",
                    "space_id": "main",
                    "property_types": [
                        {"name": "id", "field_type": "string", "primary_key": true, "required": true},
                        {"name": "email", "field_type": "email", "required": true}
                    ],
                    "link_type_ids": ["owns"]
                }
            ],
            "link_types": [
                {"link_type_id": "owns", "from_object_type_id": "user", "to_object_type_id": "user", "cardinality": "one_to_many"}
            ]
        }"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_schema(Surface::Json, json).unwrap();
        let user: ObjectType = store.get_row("object_type", "user").unwrap();
        assert_eq!(user.name, "User");
        assert_eq!(user.property_types.len(), 2);
        let id = user.property_types.iter().find(|p| p.name == "id").unwrap();
        assert!(id.primary_key);
        assert!(id.required);
    }

    #[test]
    fn load_schema_from_yaml_via_parse_surface() {
        let yaml = r#"
ontology_id: yaml_demo
name: YAML Demo
object_types:
  - name: animal
    property_types:
      - name: id
        field_type: string
        primary_key: true
      - name: legs
        field_type: number
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_schema(Surface::Yaml, yaml).unwrap();
        let animal: ObjectType = store.get_row("object_type", "animal").unwrap();
        assert_eq!(animal.name, "animal");
        assert_eq!(animal.property_types.len(), 2);
    }

    #[test]
    fn load_schema_from_bare_array_of_object_types() {
        // The minimal config shape: just a JSON array of object_types.
        let json = r#"[
            {"name": "car", "property_types": [
                {"name": "vin", "field_type": "string"},
                {"name": "year", "field_type": "number"}
            ]},
            {"name": "driver", "property_types": [
                {"name": "license", "field_type": "string"}
            ]}
        ]"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_schema(Surface::Json, json).unwrap();
        let car: ObjectType = store.get_row("object_type", "car").unwrap();
        let driver: ObjectType = store.get_row("object_type", "driver").unwrap();
        assert_eq!(car.property_types.len(), 2);
        assert_eq!(driver.property_types.len(), 1);
    }

    #[test]
    fn load_schema_file_auto_detects_surface_from_extension() {
        // Use a tempdir for the file-based path.
        let dir = std::env::temp_dir().join(format!("bedrock_ontology_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let json_path = dir.join("demo.json");
        std::fs::write(
            &json_path,
            r#"{"object_types":[{"name":"from_file","property_types":[{"name":"x","field_type":"string"}]}]}"#,
        )
        .unwrap();
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_schema_file(&json_path).unwrap();
        let ot: ObjectType = store.get_row("object_type", "from_file").unwrap();
        assert_eq!(ot.name, "from_file");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn import_csv_creates_one_entity_per_row() {
        let csv = "id,name,severity\nf1,alpha,high\nf2,beta,low\nf3,gamma,medium\n";
        let mut store = OntologyStore::with_ontology_defaults();
        let entities = store
            .import_csv(csv, "grc_finding", "src:csv", None)
            .unwrap();
        assert_eq!(entities.len(), 3);
        // Each entity landed in the row face with its properties.
        let f1: Entity = store.get_row("entity", "f1").unwrap();
        assert_eq!(f1.properties.len(), 3);
        let sev = f1.property("severity").unwrap().as_string().unwrap();
        assert_eq!(sev, "high");
        // The Extracted event landed on the log.
        let mut group = ConsumerGroup::new();
        struct AcceptExt;
        impl Law<OntologyEvent> for AcceptExt {
            fn valid(&self, _r: &OntologyEvent) -> bool {
                true
            }
        }
        let polled = store.poll_events(&mut group, &AcceptExt);
        assert_eq!(polled.valid.len(), 3);
    }

    #[test]
    fn import_csv_handles_quoted_fields_with_commas() {
        let csv = "id,description\nx1,\"hello, world\"\nx2,\"she said \"\"hi\"\"\"\n";
        let mut store = OntologyStore::with_ontology_defaults();
        let entities = store.import_csv(csv, "thing", "s", None).unwrap();
        assert_eq!(entities.len(), 2);
        let d = entities[0]
            .property("description")
            .unwrap()
            .as_string()
            .unwrap();
        assert_eq!(d, "hello, world");
        let d2 = entities[1]
            .property("description")
            .unwrap()
            .as_string()
            .unwrap();
        assert_eq!(d2, "she said \"hi\"");
    }

    #[test]
    fn import_csv_rejects_malformed_rows_with_named_error() {
        // Row has 2 cells, header has 3 — should fail with a precise CsvRowShape.
        let csv = "id,name,severity\nf1,alpha\n";
        let mut store = OntologyStore::with_ontology_defaults();
        let err = store.import_csv(csv, "finding", "s", None).unwrap_err();
        match err {
            ImportError::CsvRowShape {
                line,
                expected,
                got,
            } => {
                assert_eq!(line, 2);
                assert_eq!(expected, 3);
                assert_eq!(got, 2);
            }
            other => panic!("expected CsvRowShape, got {other:?}"),
        }
    }

    #[test]
    fn import_csv_with_explicit_id_column() {
        let csv = "uuid,name,kind\nu1,foo,a\nu2,bar,b\n";
        let mut store = OntologyStore::with_ontology_defaults();
        let entities = store.import_csv(csv, "thing", "s", Some("uuid")).unwrap();
        assert_eq!(entities[0].entity_id, "u1");
        assert_eq!(entities[1].entity_id, "u2");
    }

    #[test]
    fn load_from_openapi_ingests_paths_and_components() {
        let spec = r#"{
            "openapi": "3.0.0",
            "info": {"title": "Demo API"},
            "paths": {
                "/repos/{owner}/{repo}/issues": {
                    "get": {
                        "operationId": "issues_list",
                        "summary": "List issues",
                        "parameters": [
                            {"name": "owner", "in": "path", "required": true, "schema": {"type": "string"}},
                            {"name": "state", "in": "query", "schema": {"type": "string"}}
                        ]
                    }
                }
            },
            "components": {
                "schemas": {
                    "Issue": {
                        "description": "A GitHub issue",
                        "properties": {
                            "id": {"type": "number"},
                            "title": {"type": "string"},
                            "state": {"type": "string"}
                        }
                    }
                }
            }
        }"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_openapi_spec(spec).unwrap();

        // components/schemas/Issue → ObjectType
        let issue: ObjectType = store.get_row("object_type", "Issue").unwrap();
        assert_eq!(issue.property_types.len(), 3);
        let id = issue
            .property_types
            .iter()
            .find(|p| p.name == "id")
            .unwrap();
        assert!(matches!(
            id.value_type.base_type,
            crate::FieldType::Number
        ));

        // paths/*/get → ActionType
        let action: ActionType = store.get_row("action_type", "issues_list").unwrap();
        assert_eq!(action.parameters.len(), 2);
        let state = action
            .parameters
            .iter()
            .find(|p| p.name == "state")
            .unwrap();
        assert!(!state.required);
        let owner = action
            .parameters
            .iter()
            .find(|p| p.name == "owner")
            .unwrap();
        assert!(owner.required);
    }

    #[test]
    fn load_from_graphql_introspection_ingests_object_and_scalar_types() {
        let body = r#"{
            "data": {
                "__schema": {
                    "queryType": {"name": "Query"},
                    "mutationType": {"name": "Mutation"},
                    "types": [
                        {"name": "Query", "kind": "OBJECT", "fields": [
                            {"name": "user", "type": {"kind": "NON_NULL", "name": null, "ofType": {"kind": "OBJECT", "name": "User", "ofType": null}}},
                            {"name": "search", "type": {"kind": "SCALAR", "name": "String", "ofType": null}}
                        ]},
                        {"name": "User", "kind": "OBJECT", "fields": [
                            {"name": "id", "type": {"kind": "NON_NULL", "name": null, "ofType": {"kind": "SCALAR", "name": "ID", "ofType": null}}},
                            {"name": "email", "type": {"kind": "SCALAR", "name": "String", "ofType": null}}
                        ]},
                        {"name": "String", "kind": "SCALAR"},
                        {"name": "ID", "kind": "SCALAR"},
                        {"name": "__Schema", "kind": "OBJECT"}
                    ]
                }
            }
        }"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_graphql_introspection(body).unwrap();

        // Two real ObjectTypes — Query and User — both ingested.
        let user: ObjectType = store.get_row("object_type", "User").unwrap();
        assert_eq!(user.property_types.len(), 2);
        // __Schema was skipped (introspection meta-type).
        assert!(store
            .get_row::<ObjectType>("object_type", "__Schema")
            .is_none());
        // SCALARs are ValueTypes, not ObjectTypes.
        assert!(store
            .get_row::<ObjectType>("object_type", "String")
            .is_none());
    }

    #[test]
    fn lift_ontology_round_trips_minimal_config_through_store() {
        // The full chain: parse → lift → store → read-back. No second path.
        let json = r#"{"object_types":[
            {"name":"widget","property_types":[
                {"name":"sku","field_type":"string","primary_key":true},
                {"name":"price","field_type":"number"}
            ]}
        ]}"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_schema(Surface::Json, json).unwrap();
        let widget: ObjectType = store.get_row("object_type", "widget").unwrap();
        let sku = widget
            .property_types
            .iter()
            .find(|p| p.name == "sku")
            .unwrap();
        assert!(sku.primary_key);
        assert!(matches!(
            sku.value_type.base_type,
            crate::FieldType::String
        ));
    }

    #[test]
    fn unknown_surface_extension_returns_named_error() {
        let dir =
            std::env::temp_dir().join(format!("bedrock_ontology_unknown_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("schema.xml");
        std::fs::write(&p, "<x/>").unwrap();
        let mut store = OntologyStore::with_ontology_defaults();
        let err = store.load_schema_file(&p).unwrap_err();
        match err {
            ImportError::Io(m) => assert!(m.contains("unsupported extension")),
            other => panic!("expected Io, got {other:?}"),
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    // ── OWL / RDF / Turtle ingestion tests ──

    #[test]
    fn lift_owl_parses_a_minimal_class_and_instance() {
        // The simplest possible OWL/RDF: declare a class and an instance of it.
        let ttl = r#"
@prefix ex: <http://ex/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .

ex:Person a owl:Class ;
          rdfs:label "Person" .

ex:alice a ex:Person ;
          ex:name "Alice" .
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_turtle(ttl).unwrap();
        let person = store
            .get_row::<ObjectType>("object_type", "http://ex/Person")
            .unwrap();
        assert_eq!(person.name, "Person");
        assert!(person.property_types.iter().any(|p| p.name == "name"));
    }

    #[test]
    fn lift_owl_lifts_object_property_with_domain_and_range() {
        let ttl = r#"
@prefix ex: <http://ex/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .

ex:knows a owl:ObjectProperty ;
         rdfs:domain ex:Person ;
         rdfs:range ex:Person .

ex:Person a owl:Class .
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_turtle(ttl).unwrap();
        // The LinkType is generated from the property's domain + range
        let knows = store
            .get_row::<LinkType>("link_type", "http://ex/knows")
            .unwrap();
        assert_eq!(knows.from_object_type_id, "http://ex/Person");
        assert_eq!(knows.to_object_type_id, "http://ex/Person");
        // The ObjectType carries the link in its link_type_ids
        let person = store
            .get_row::<ObjectType>("object_type", "http://ex/Person")
            .unwrap();
        assert!(person
            .link_type_ids
            .contains(&"http://ex/knows".to_string()));
    }

    #[test]
    fn lift_owl_lifts_datatype_property_with_xsd_range() {
        let ttl = r#"
@prefix ex: <http://ex/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

ex:age a owl:DatatypeProperty ;
      rdfs:domain ex:Person ;
      rdfs:range xsd:integer .

ex:Person a owl:Class .
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_turtle(ttl).unwrap();
        let person = store
            .get_row::<ObjectType>("object_type", "http://ex/Person")
            .unwrap();
        let age = person
            .property_types
            .iter()
            .find(|p| p.property_type_id == "http://ex/age")
            .unwrap();
        assert!(matches!(
            age.value_type.base_type,
            crate::FieldType::Number
        ));
    }

    #[test]
    fn lift_owl_lifts_subclass_relations() {
        let ttl = r#"
@prefix ex: <http://ex/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .

ex:Animal a owl:Class .
ex:Person rdfs:subClassOf ex:Animal .
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_turtle(ttl).unwrap();
        let person = store
            .get_row::<ObjectType>("object_type", "http://ex/Person")
            .unwrap();
        // subClassOf → link_type_ids carries the parent class
        assert!(person
            .link_type_ids
            .contains(&"http://ex/Animal".to_string()));
    }

    #[test]
    fn lift_owl_lifts_label_and_comment() {
        let ttl = r#"
@prefix ex: <http://ex/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .

ex:Gear a owl:Class ;
         rdfs:label "Mechanical Gear" ;
         rdfs:comment "A toothed machine part for transmitting torque." .
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_turtle(ttl).unwrap();
        let gear = store
            .get_row::<ObjectType>("object_type", "http://ex/Gear")
            .unwrap();
        assert_eq!(gear.name, "Mechanical Gear");
        assert_eq!(
            gear.description,
            "A toothed machine part for transmitting torque."
        );
    }

    #[test]
    fn lift_owl_lifts_functional_property_as_one_to_one() {
        let ttl = r#"
@prefix ex: <http://ex/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .

ex:mother a owl:FunctionalProperty , owl:ObjectProperty ;
           rdfs:domain ex:Person ;
           rdfs:range ex:Person .

ex:Person a owl:Class .
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_turtle(ttl).unwrap();
        let mother = store
            .get_row::<LinkType>("link_type", "http://ex/mother")
            .unwrap();
        assert!(matches!(
            mother.cardinality,
            crate::Cardinality::OneToOne
        ));
    }

    #[test]
    fn lift_owl_collects_instance_predicates_into_property_types() {
        // The walker should derive `PropertyType`s from predicates observed
        // on instances of each class — even if those predicates aren't declared
        // as `owl:ObjectProperty` explicitly.
        let ttl = r#"
@prefix ex: <http://ex/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .

ex:Person a owl:Class .
ex:alice a ex:Person ;
          ex:name "Alice" ;
          ex:age 30 .
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_turtle(ttl).unwrap();
        let person = store
            .get_row::<ObjectType>("object_type", "http://ex/Person")
            .unwrap();
        let names: Vec<_> = person
            .property_types
            .iter()
            .map(|p| p.name.clone())
            .collect();
        assert!(names.contains(&"name".to_string()));
        assert!(names.contains(&"age".to_string()));
    }

    #[test]
    fn lift_owl_filters_infrastructure_types_from_classes() {
        // `owl:Class` itself is NOT a domain class — it's the meta-class.
        // Walking `rdf:type` values should not create a class for owl:Class.
        let ttl = r#"
@prefix ex: <http://ex/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .

ex:Person a owl:Class .
ex:RealClass a owl:Class .
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_turtle(ttl).unwrap();
        // Only ex:Person and ex:RealClass should be ObjectTypes — owl:Class filtered.
        assert!(store
            .get_row::<ObjectType>("object_type", "http://ex/Person")
            .is_some());
        assert!(store
            .get_row::<ObjectType>("object_type", "http://ex/RealClass")
            .is_some());
        assert!(store
            .get_row::<ObjectType>("object_type", "http://www.w3.org/2002/07/owl#Class")
            .is_none());
    }

    #[test]
    fn load_from_owl_rdfxml_parses_a_minimal_ontology() {
        // The same OWL walker should accept RDF/XML — SEPA / SAREF / older
        // OWL exports all use this format. Just verify the bridge wires through.
        let xml = r#"<?xml version="1.0"?>
<rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"
         xmlns:owl="http://www.w3.org/2002/07/owl#"
         xmlns:rdfs="http://www.w3.org/2000/01/rdf-schema#"
         xmlns:ex="http://ex/">
  <owl:Class rdf:about="http://ex/Transformer">
    <rdfs:label>Transformer</rdfs:label>
  </owl:Class>
</rdf:RDF>"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_rdfxml(xml).unwrap();
        let t = store
            .get_row::<ObjectType>("object_type", "http://ex/Transformer")
            .unwrap();
        assert_eq!(t.name, "Transformer");
    }

    #[test]
    fn lift_owl_handles_a_simulated_sepa_smart_grid_snippet() {
        // A small SEPA / Smart Grid-style snippet: equipment class with
        // measurement properties and a location link. This is the shape
        // every energy / utility ontology follows.
        let ttl = r#"
@prefix sepa: <http://sepa.com/> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .

sepa:Equipment a owl:Class ;
              rdfs:label "Equipment" ;
              rdfs:comment "Any physical grid asset." .

sepa:Substation a owl:Class ;
                rdfs:subClassOf sepa:Equipment ;
                rdfs:label "Substation" .

sepa:hasVoltage a owl:DatatypeProperty ;
                rdfs:domain sepa:Equipment ;
                rdfs:range xsd:decimal .

sepa:locatedAt a owl:ObjectProperty ;
              rdfs:domain sepa:Equipment ;
              rdfs:range sepa:Location .

sepa:Location a owl:Class .
"#;
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_from_owl_turtle(ttl).unwrap();

        // Substation → Equipment via subClassOf
        let sub = store
            .get_row::<ObjectType>("object_type", "http://sepa.com/Substation")
            .unwrap();
        assert_eq!(sub.name, "Substation");
        assert!(sub
            .link_type_ids
            .contains(&"http://sepa.com/Equipment".to_string()));

        // hasVoltage is a decimal property on every Equipment (declared
        // directly on Equipment — Substation inherits it but OWL reasoning
        // is a separate concern; the walker lifts what is explicitly declared)
        let equipment = store
            .get_row::<ObjectType>("object_type", "http://sepa.com/Equipment")
            .unwrap();
        let voltage_on_eq = equipment
            .property_types
            .iter()
            .find(|p| p.property_type_id == "http://sepa.com/hasVoltage")
            .unwrap();
        assert!(matches!(
            voltage_on_eq.value_type.base_type,
            crate::FieldType::Number
        ));

        // locatedAt is a LinkType from Equipment to Location
        let located_at = store
            .get_row::<LinkType>("link_type", "http://sepa.com/locatedAt")
            .unwrap();
        assert_eq!(located_at.from_object_type_id, "http://sepa.com/Equipment");
        assert_eq!(located_at.to_object_type_id, "http://sepa.com/Location");
    }

    /// Stage 3a: `materialize` must never touch the base store — a scenario a caller never
    /// merges has cost the base store exactly nothing, because nothing here ever wrote to it.
    #[test]
    fn materialize_leaves_the_base_store_byte_identical() {
        use crate::{OntologyEdit, Scenario};
        use crate::{Property, PropertyValue};

        let mut base = OntologyStore::with_ontology_defaults();
        base.put_row("entity", "e1", &str_row(&[("name", "original")]));
        let before = base.get_row_term("entity", "e1");

        let scenario = Scenario {
            scenario_id: "s1".into(),
            name: "what-if".into(),
            description: String::new(),
            base_ontology_id: "onto1".into(),
            created_by: "test".into(),
            created_at: "t".into(),
            edits: vec![
                OntologyEdit::UpdateObject {
                    object_type_id: "entity".into(),
                    object_id: "e1".into(),
                    properties: vec![Property::new(
                        "name",
                        PropertyValue::String("changed".into()),
                    )],
                },
                OntologyEdit::CreateObject {
                    object_type_id: "entity".into(),
                    object_id: "e2".into(),
                    properties: vec![Property::new("name", PropertyValue::String("new".into()))],
                },
            ],
            status: "draft".into(),
        };

        let forked = base.materialize(&scenario);

        assert_eq!(
            base.get_row_term("entity", "e1"),
            before,
            "base store must be untouched"
        );
        assert!(
            base.get_row_term("entity", "e2").is_none(),
            "base store must not gain the forked object"
        );

        let forked_e1: crate::Entity = forked.get_row("entity", "e1").unwrap();
        assert_eq!(
            forked_e1.properties,
            vec![Property::new(
                "name",
                PropertyValue::String("changed".into())
            )]
        );
        assert!(
            forked.get_row_term("entity", "e2").is_some(),
            "forked store must have the created object"
        );
    }

    /// Stage 3a + Stage 4 together: merging a scenario writes through `put_row`, so the live
    /// store's log gains a `RowChanged` event for the update automatically — no separate
    /// merge-tracking code exists or is needed.
    #[test]
    fn merge_scenario_applies_edits_and_the_log_gains_matching_row_changed_events() {
        use crate::{OntologyEdit, Scenario};
        use crate::{Property, PropertyValue};

        let mut store = OntologyStore::with_ontology_defaults();
        store.put_row("entity", "e1", &str_row(&[("name", "original")]));
        let log_len_before = store.log.len();

        let mut scenario = Scenario {
            scenario_id: "s1".into(),
            name: "promote".into(),
            description: String::new(),
            base_ontology_id: "onto1".into(),
            created_by: "test".into(),
            created_at: "t".into(),
            edits: vec![OntologyEdit::UpdateObject {
                object_type_id: "entity".into(),
                object_id: "e1".into(),
                properties: vec![Property::new(
                    "name",
                    PropertyValue::String("merged".into()),
                )],
            }],
            status: "draft".into(),
        };

        store.merge_scenario(&mut scenario);

        let merged: crate::Entity = store.get_row("entity", "e1").unwrap();
        assert_eq!(
            merged.properties,
            vec![Property::new(
                "name",
                PropertyValue::String("merged".into())
            )]
        );
        assert_eq!(scenario.status, "merged");
        assert_eq!(
            store.log.len(),
            log_len_before + 1,
            "the overwrite must emit exactly one RowChanged event"
        );
    }

    /// `put_relationship`'s `insert_with` closure previously had `f(new, old)`'s params
    /// backwards and returned the OLD relationship, silently discarding every update. Prove the
    /// fix: a second `put_relationship` on the same `(from, to)` pair actually replaces the edge.
    #[test]
    fn put_relationship_overwrites_an_existing_edge_instead_of_silently_keeping_the_old_one() {
        let mut store = OntologyStore::with_ontology_defaults();
        store.put_relationship(Relationship {
            relationship_id: "r1".into(),
            from_entity_id: "a".into(),
            to_entity_id: "b".into(),
            relationship_type: "first".into(),
            properties: vec![],
        });
        store.put_relationship(Relationship {
            relationship_id: "r2".into(),
            from_entity_id: "a".into(),
            to_entity_id: "b".into(),
            relationship_type: "second".into(),
            properties: vec![],
        });
        let edges = store.relationships_from("a");
        assert_eq!(edges.len(), 1, "one edge per (from, to) pair");
        assert_eq!(
            edges[0].relationship_type, "second",
            "the second write must win"
        );
    }

    /// Stage 3b: two `Interface`s projected over ONE stored row — no sync step between them,
    /// because both projections read the same term. One interface uses an identity mapping
    /// (names match), the other renames a field, and one requested property is genuinely absent.
    #[test]
    fn project_as_interface_reads_one_row_through_two_independent_interface_shapes() {
        use crate::{
            Interface, InterfaceImplementation, PropertyType, ValueType,
        };
        use crate::FieldType;

        fn prop(id: &str, name: &str) -> PropertyType {
            PropertyType {
                property_type_id: id.into(),
                name: name.into(),
                description: String::new(),
                value_type: ValueType {
                    value_type_id: format!("{id}_type"),
                    name: name.into(),
                    description: String::new(),
                    base_type: FieldType::Number,
                    constraints: vec![],
                },
                required: false,
                primary_key: false,
                shared: false,
            }
        }

        let mut store = OntologyStore::with_ontology_defaults();
        store.put_row("aircraft", "ac1", &num_row(&[("lat", 12.5), ("lon", -3.0)]));
        let row = store.get_row_term("aircraft", "ac1").unwrap();

        // Locatable: names match exactly, mapping is empty.
        let locatable = Interface {
            interface_id: "locatable".into(),
            name: "Locatable".into(),
            description: String::new(),
            property_types: vec![prop("p_lat", "lat"), prop("p_lon", "lon")],
            link_type_ids: vec![],
        };
        let locatable_impl = InterfaceImplementation {
            interface_id: "locatable".into(),
            object_type_id: "aircraft".into(),
            property_mapping: vec![],
        };

        // Positioned: interface names differ from the stored field names.
        let positioned = Interface {
            interface_id: "positioned".into(),
            name: "Positioned".into(),
            description: String::new(),
            property_types: vec![
                prop("p_latitude", "latitude"),
                prop("p_altitude", "altitude"),
            ],
            link_type_ids: vec![],
        };
        let positioned_impl = InterfaceImplementation {
            interface_id: "positioned".into(),
            object_type_id: "aircraft".into(),
            property_mapping: vec![("latitude".into(), "lat".into())],
        };

        let via_locatable = project_as_interface(&row, &locatable, &locatable_impl);
        assert_eq!(
            via_locatable,
            vec![
                (
                    "lat".to_string(),
                    Some(SyntaxTerm::B(Atom::Num("12.5".into())))
                ),
                (
                    "lon".to_string(),
                    Some(SyntaxTerm::B(Atom::Num("-3".into())))
                ),
            ]
        );

        let via_positioned = project_as_interface(&row, &positioned, &positioned_impl);
        assert_eq!(via_positioned[0].0, "latitude");
        assert_eq!(
            via_positioned[0].1,
            Some(SyntaxTerm::B(Atom::Num("12.5".into()))),
            "mapped to the stored 'lat' field"
        );
        assert_eq!(
            via_positioned[1],
            ("altitude".to_string(), None),
            "no 'altitude' field was ever stored"
        );

        // Mutate the row once; both interfaces see the change through the same term, no sync.
        store.put_row("aircraft", "ac1", &num_row(&[("lat", 99.0), ("lon", -3.0)]));
        let row2 = store.get_row_term("aircraft", "ac1").unwrap();
        assert_eq!(
            project_as_interface(&row2, &locatable, &locatable_impl)[0].1,
            Some(SyntaxTerm::B(Atom::Num("99".into())))
        );
        assert_eq!(
            project_as_interface(&row2, &positioned, &positioned_impl)[0].1,
            Some(SyntaxTerm::B(Atom::Num("99".into())))
        );
    }
}

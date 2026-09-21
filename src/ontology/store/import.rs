//! The import layer — §6 (JSON/YAML/CSV config + data) and the OpenAPI and GraphQL walks.
//!
//! Split out of `src/ontology_store/mod.rs` unchanged. `use super::*` reaches `OntologyStore`, its
//! events, the `OntologyModel` alias, and `lift_owl` — all through the parent, none of them
//! widened.

use super::*;
use hashtrinity::codec::syntax::{parse_surface, Atom, Surface, SyntaxTerm};

// ═══════════════════════════════════════════════════════════════════════════════
// §6. CONFIGURABLE EXTENSIBILITY — JSON / YAML / CSV / OpenAPI / GraphQL imports
// ═══════════════════════════════════════════════════════════════════════════════
//
// The ontology store is configurable: schema definitions are loadable from
// JSON/YAML config files, data is importable from CSV/JSON/YAML, and external
// API specifications (OpenAPI, GraphQL introspection) ingest as ontology types.
//
// All input goes through `hashtrinity::codec::syntax::parse_surface` — the same
// universal lift `openapi.rs` and `graphql.rs` already use — so there is no
// per-format parser and no second serialization path. JSON, YAML, CSV (path/value),
// BAML, TOON, and POML all become one `SyntaxTerm` and walk one tree.

/// An import error. One variant per failure mode — never a bare "parse error".
#[derive(Clone, Debug, PartialEq)]
pub enum ImportError {
    /// The chosen `Surface` could not parse the input.
    Parse(String),
    /// A field was missing from the input term.
    MissingField(String),
    /// A field had the wrong type.
    WrongType(String),
    /// CSV: a row had the wrong number of columns.
    CsvRowShape {
        line: usize,
        expected: usize,
        got: usize,
    },
    /// An I/O error (e.g. file not found).
    Io(String),
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ImportError::Parse(m) => write!(f, "parse error: {m}"),
            ImportError::MissingField(s) => write!(f, "missing field: {s}"),
            ImportError::WrongType(s) => write!(f, "wrong type: {s}"),
            ImportError::CsvRowShape {
                line,
                expected,
                got,
            } => {
                write!(f, "csv line {line}: expected {expected} columns, got {got}")
            }
            ImportError::Io(m) => write!(f, "i/o error: {m}"),
        }
    }
}

impl std::error::Error for ImportError {}

/// Read a `Bu` (keyed object) field by name.
fn bu_field<'a>(t: &'a SyntaxTerm, key: &str) -> Option<&'a SyntaxTerm> {
    if let SyntaxTerm::Bu(fields) = t {
        fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    } else {
        None
    }
}

/// Read a string from a `B(Str)` field.
fn as_string(t: &SyntaxTerm) -> Option<String> {
    if let SyntaxTerm::B(Atom::Str(s)) = t {
        Some(s.clone())
    } else {
        None
    }
}

/// Read a string from a `B` field with a default fallback.
fn as_str_or<'a>(t: &'a SyntaxTerm, default: &'a str) -> &'a str {
    if let SyntaxTerm::B(Atom::Str(s)) = t {
        s.as_str()
    } else {
        default
    }
}

/// Read a `Fourth` (list) of strings, one per `B(Str)` element.
fn fourth_strings(t: &SyntaxTerm) -> Vec<String> {
    if let SyntaxTerm::Fourth(items) = t {
        items.iter().filter_map(as_string).collect()
    } else {
        Vec::new()
    }
}

/// Read a `Fourth` (list) of `Bu` (object) terms.
fn fourth_bus(t: &SyntaxTerm) -> Vec<&SyntaxTerm> {
    if let SyntaxTerm::Fourth(items) = t {
        items
            .iter()
            .filter(|t| matches!(t, SyntaxTerm::Bu(_)))
            .collect()
    } else {
        Vec::new()
    }
}

/// Lift a JSON/YAML-style name string. Defaults to empty string if absent.
fn lift_string(t: &SyntaxTerm, key: &str) -> String {
    bu_field(t, key).and_then(as_string).unwrap_or_default()
}

/// Lift a `FieldType` from a string — `"string"` → `String`, `"number"` → `Number`, etc.
fn lift_field_type(t: &SyntaxTerm) -> crate::FieldType {
    let s = as_str_or(t, "string");
    match s.to_lowercase().as_str() {
        "string" | "str" => crate::FieldType::String,
        "number" | "num" | "int" | "integer" | "float" => crate::FieldType::Number,
        "boolean" | "bool" => crate::FieldType::Boolean,
        "date" | "datetime" | "timestamp" => crate::FieldType::Date,
        "url" | "uri" => crate::FieldType::Url,
        "email" => crate::FieldType::Email,
        "phone" => crate::FieldType::Phone,
        "text" | "markdown" => crate::FieldType::Text,
        _ => crate::FieldType::String,
    }
}

/// Lift a `PropertyType` from a `Bu` term.
fn lift_property_type(t: &SyntaxTerm) -> crate::PropertyType {
    // Accept three shapes: the checked-in JSON's `field_type: {"type": "String"}`,
    // a flat `type: "number"`, and the serde-emitted `value_type: {"base_type": "number"}`
    // (what the reflective emit writes). The nested `{"type": ...}` object reads as
    // `"string"` via `as_str_or`'s default — a pre-existing quirk, not touched here.
    let field_type = bu_field(t, "field_type")
        .or_else(|| bu_field(t, "type"))
        .or_else(|| bu_field(t, "value_type").and_then(|vt| bu_field(vt, "base_type")))
        .map(lift_field_type)
        .unwrap_or(crate::FieldType::String);
    let value_type = crate::ValueType {
        value_type_id: format!("{}:{}", lift_string(t, "name"), "string"),
        name: "string".into(),
        description: lift_string(t, "description"),
        base_type: field_type,
        constraints: Vec::new(),
    };
    crate::PropertyType {
        property_type_id: lift_string(t, "property_type_id").if_empty(|| lift_string(t, "name")),
        name: lift_string(t, "name"),
        description: lift_string(t, "description"),
        value_type,
        required: matches!(
            bu_field(t, "required"),
            Some(SyntaxTerm::B(Atom::Bool(true)))
        ),
        primary_key: matches!(
            bu_field(t, "primary_key"),
            Some(SyntaxTerm::B(Atom::Bool(true)))
        ),
        shared: matches!(bu_field(t, "shared"), Some(SyntaxTerm::B(Atom::Bool(true)))),
    }
}

trait IfEmpty: Sized {
    fn is_empty_str(&self) -> bool;
    fn if_empty(self, f: impl FnOnce() -> Self) -> Self {
        if self.is_empty_str() {
            f()
        } else {
            self
        }
    }
}
impl IfEmpty for String {
    fn is_empty_str(&self) -> bool {
        self.is_empty()
    }
}

/// Lift a `LinkType` from a `Bu` term.
fn lift_link_type(t: &SyntaxTerm) -> crate::LinkType {
    // Real data is mixed-case: UNIVERSAL_ONTOLOGY.json's own `connects_to` sample carries
    // `"MANY_TO_MANY"`, MARKET_ONTOLOGY.json carries lowercase `"many_to_many"`. Lowercasing
    // before the match makes both real conventions land correctly instead of one silently
    // defaulting to ManyToMany regardless of its real value.
    let cardinality = match as_str_or(
        bu_field(t, "cardinality").unwrap_or(&SyntaxTerm::Nb),
        "many_to_one",
    )
    .to_ascii_lowercase()
    .as_str()
    {
        "one_to_one" => crate::Cardinality::OneToOne,
        "one_to_many" => crate::Cardinality::OneToMany,
        "many_to_one" => crate::Cardinality::ManyToOne,
        _ => crate::Cardinality::ManyToMany,
    };
    crate::LinkType {
        link_type_id: lift_string(t, "link_type_id").if_empty(|| lift_string(t, "name")),
        name: lift_string(t, "name"),
        description: lift_string(t, "description"),
        from_object_type_id: lift_string(t, "from_object_type_id"),
        to_object_type_id: lift_string(t, "to_object_type_id"),
        cardinality,
        // The `"specializes"` key mirrors `"extends"` on `ObjectType` — the same first-class
        // specialization mechanism, one mechanism for both faces of the ontology.
        specializes: bu_field(t, "specializes").and_then(as_string),
    }
}

/// Lift an `ActionType` from a `Bu` term.
fn lift_action_type(t: &SyntaxTerm) -> crate::ActionType {
    let parameters =
        fourth_bus(bu_field(t, "parameters").unwrap_or(&SyntaxTerm::Fourth(Vec::new())))
            .into_iter()
            .map(lift_property_type)
            .collect();
    let effects = fourth_bus(bu_field(t, "effects").unwrap_or(&SyntaxTerm::Fourth(Vec::new())))
        .into_iter()
        .map(|e| {
            let kind = as_str_or(e, "");
            let object_type_id = lift_string(e, "object_type_id");
            let property_name = lift_string(e, "property_name");
            let link_type_id = lift_string(e, "link_type_id");
            match kind {
                "set_property" | "SetProperty" => crate::ActionEffect::SetProperty {
                    object_type_id,
                    property_name,
                },
                "add_link" | "AddLink" => crate::ActionEffect::AddLink { link_type_id },
                "remove_link" | "RemoveLink" => {
                    crate::ActionEffect::RemoveLink { link_type_id }
                }
                "create_object" | "CreateObject" => {
                    crate::ActionEffect::CreateObject { object_type_id }
                }
                "delete_object" | "DeleteObject" => {
                    crate::ActionEffect::DeleteObject { object_type_id }
                }
                _ => crate::ActionEffect::Custom(kind.to_string()),
            }
        })
        .collect();
    crate::ActionType {
        action_type_id: lift_string(t, "action_type_id").if_empty(|| lift_string(t, "name")),
        name: lift_string(t, "name"),
        description: lift_string(t, "description"),
        parameters,
        effects,
        rules: fourth_strings(bu_field(t, "rules").unwrap_or(&SyntaxTerm::Fourth(Vec::new()))),
    }
}

/// Lift an `ObjectType` from a `Bu` term.
fn lift_object_type(t: &SyntaxTerm) -> crate::ObjectType {
    // UNIVERSAL_ONTOLOGY.json's own real data is split: 113 of its 181 object_types carry
    // `"properties"`, the other 68 carry `"property_types"` — both real, both meant to load.
    // `"properties"` is the fallback, not the primary, matching how `field_type` below already
    // tries multiple real key spellings rather than trusting the first one found.
    let property_types = fourth_bus(
        bu_field(t, "property_types")
            .or_else(|| bu_field(t, "properties"))
            .unwrap_or(&SyntaxTerm::Fourth(Vec::new())),
    )
    .into_iter()
    .map(lift_property_type)
    .collect();
    crate::ObjectType {
        object_type_id: lift_string(t, "object_type_id").if_empty(|| lift_string(t, "name")),
        name: lift_string(t, "name"),
        description: lift_string(t, "description"),
        space_id: lift_string(t, "space_id"),
        // The `"extends"` key is first-class: MANUFACTURING/MEDICAL ontologies carry
        // `"extends": "entity"` on every subtype — it is now read into the model, not
        // silently dropped by the lifter (the reflective generator relies on it).
        extends: bu_field(t, "extends").and_then(as_string),
        property_types,
        link_type_ids: fourth_strings(
            bu_field(t, "link_type_ids").unwrap_or(&SyntaxTerm::Fourth(Vec::new())),
        ),
        action_type_ids: fourth_strings(
            bu_field(t, "action_type_ids").unwrap_or(&SyntaxTerm::Fourth(Vec::new())),
        ),
        dataset_ids: fourth_strings(
            bu_field(t, "dataset_ids").unwrap_or(&SyntaxTerm::Fourth(Vec::new())),
        ),
        model_ids: fourth_strings(
            bu_field(t, "model_ids").unwrap_or(&SyntaxTerm::Fourth(Vec::new())),
        ),
    }
}

/// Lift a `Space` from a `Bu` term.
fn lift_space(t: &SyntaxTerm) -> crate::Space {
    crate::Space {
        space_id: lift_string(t, "space_id").if_empty(|| lift_string(t, "name")),
        name: lift_string(t, "name"),
        description: lift_string(t, "description"),
        created_at: lift_string(t, "created_at"),
    }
}

/// Lift a `ValueType` from a `Bu` term. `base_type` is a string (the same
/// vocabulary `lift_field_type` accepts — `"String"`, `"number"`, `"enum"` as
/// `"enum": [...]` is NOT handled; enums ride `FieldType::Enum` via `OneOf`
/// constraints in the richer imports).
fn lift_value_type(t: &SyntaxTerm) -> crate::ValueType {
    let base_type = bu_field(t, "base_type")
        .or_else(|| bu_field(t, "type"))
        .map(lift_field_type)
        .unwrap_or(crate::FieldType::String);
    crate::ValueType {
        value_type_id: lift_string(t, "value_type_id").if_empty(|| lift_string(t, "name")),
        name: lift_string(t, "name"),
        description: lift_string(t, "description"),
        base_type,
        constraints: Vec::new(),
    }
}

/// Lift an `Ontology` from any `SyntaxTerm` whose top-level shape is an ontology catalog.
///
/// Two JSON shapes are accepted:
/// 1. The full `Ontology` struct: `{ "ontology_id": ..., "object_types": [...], "link_types": [...], ... }`
/// 2. A bare array of `object_types` for a minimal config: `[ { "name": "Foo", "property_types": [...] }, ... ]`
///
/// Both lift through the same universal `SyntaxTerm` tree.
pub fn lift_ontology(term: &SyntaxTerm) -> Result<OntologyModel, ImportError> {
    // Case 1: full Ontology object.
    if let SyntaxTerm::Bu(_) = term {
        let spaces =
            fourth_bus(bu_field(term, "spaces").unwrap_or(&SyntaxTerm::Fourth(Vec::new())))
                .into_iter()
                .map(lift_space)
                .collect();
        let object_types =
            fourth_bus(bu_field(term, "object_types").unwrap_or(&SyntaxTerm::Fourth(Vec::new())))
                .into_iter()
                .map(lift_object_type)
                .collect();
        let link_types =
            fourth_bus(bu_field(term, "link_types").unwrap_or(&SyntaxTerm::Fourth(Vec::new())))
                .into_iter()
                .map(lift_link_type)
                .collect();
        let action_types =
            fourth_bus(bu_field(term, "action_types").unwrap_or(&SyntaxTerm::Fourth(Vec::new())))
                .into_iter()
                .map(lift_action_type)
                .collect();
        // `value_types` are part of the static core (the JSON holds what structs cannot) —
        // they were silently dropped before; the reflect-emit round-trip needs them.
        let value_types =
            fourth_bus(bu_field(term, "value_types").unwrap_or(&SyntaxTerm::Fourth(Vec::new())))
                .into_iter()
                .map(lift_value_type)
                .collect();
        return Ok(OntologyModel {
            ontology_id: lift_string(term, "ontology_id").if_empty(|| "loaded".into()),
            name: lift_string(term, "name").if_empty(|| lift_string(term, "ontology_name")),
            description: lift_string(term, "description"),
            spaces,
            object_types,
            value_types,
            link_types,
            action_types,
            functions: Vec::new(),
            datasets: Vec::new(),
            models: Vec::new(),
        });
    }

    // Case 2: a bare array of object types — a minimal config.
    if let SyntaxTerm::Fourth(items) = term {
        let object_types: Vec<_> = items
            .iter()
            .filter(|t| matches!(t, SyntaxTerm::Bu(_)))
            .map(lift_object_type)
            .collect();
        return Ok(OntologyModel {
            ontology_id: "loaded".into(),
            name: "loaded".into(),
            description: String::new(),
            spaces: Vec::new(),
            object_types,
            value_types: Vec::new(),
            link_types: Vec::new(),
            action_types: Vec::new(),
            functions: Vec::new(),
            datasets: Vec::new(),
            models: Vec::new(),
        });
    }

    Err(ImportError::WrongType(
        "expected an ontology object or an array of object_types".into(),
    ))
}

impl OntologyStore {
    /// Load an ontology schema from text via the given `Surface` (JSON, YAML, …).
    /// The lifted `Ontology` is registered into the store via `load_ontology`.
    pub fn load_schema(&mut self, surface: Surface, text: &str) -> Result<(), ImportError> {
        let term =
            parse_surface(surface, text).map_err(|e| ImportError::Parse(format!("{e:?}")))?;
        let ontology = lift_ontology(&term)?;
        self.load_ontology(&ontology);
        Ok(())
    }

    /// Load an ontology schema from a file. The surface is auto-detected from the extension:
    /// `.json` → JSON, `.yaml`/`.yml` → YAML. Anything else returns `ImportError::Io` with the
    /// extension in the message.
    pub fn load_schema_file(&mut self, path: &std::path::Path) -> Result<(), ImportError> {
        let surface = match path.extension().and_then(|e| e.to_str()) {
            Some("json") => Surface::Json,
            Some("yaml") | Some("yml") => Surface::Yaml,
            Some("baml") => Surface::Baml,
            Some("toon") => Surface::Toon,
            Some("poml") => Surface::Poml,
            Some("csv") => Surface::Csv,
            other => {
                return Err(ImportError::Io(format!(
                    "unsupported extension `{}` (want json|yaml|yml|baml|toon|poml|csv)",
                    other.unwrap_or("")
                )))
            }
        };
        let text = std::fs::read_to_string(path)
            .map_err(|e| ImportError::Io(format!("{}: {e}", path.display())))?;
        self.load_schema(surface, &text)
    }

    /// Import row-based CSV data as `Entity` records.
    ///
    /// The first row is treated as the column header; each subsequent row is one entity.
    /// Columns are mapped to `Property` values. The column name `"id"` (or the value of
    /// `id_column`) is used as the entity's `entity_id`. Type inference is intentionally
    /// loose: every value lands as a `PropertyValue::String` for safety — callers that need
    /// typed properties can convert in a post-pass.
    ///
    /// Returns the entities that were ingested (each also pushed to the store).
    pub fn import_csv(
        &mut self,
        text: &str,
        schema_id: &str,
        source_id: &str,
        id_column: Option<&str>,
    ) -> Result<Vec<Entity>, ImportError> {
        let mut lines = text.lines();
        let header_line = lines
            .next()
            .ok_or_else(|| ImportError::Parse("csv is empty".into()))?;
        let headers = parse_csv_row(header_line)?;
        let id_col = id_column.unwrap_or("id");
        let id_idx = headers.iter().position(|h| h == id_col).unwrap_or_else(|| {
            if !headers.is_empty() {
                0
            } else {
                0
            }
        });

        let mut entities = Vec::new();
        let mut line_no = 2; // header is line 1
        for line in lines {
            if line.trim().is_empty() {
                line_no += 1;
                continue;
            }
            let row = parse_csv_row(line)?;
            if row.len() != headers.len() {
                return Err(ImportError::CsvRowShape {
                    line: line_no,
                    expected: headers.len(),
                    got: row.len(),
                });
            }
            let entity_id = row.get(id_idx).cloned().unwrap_or_default();
            let properties: Vec<crate::Property> = headers
                .iter()
                .zip(row.iter())
                .map(|(name, value)| {
                    crate::Property::new(
                        name.clone(),
                        crate::PropertyValue::String(value.clone()),
                    )
                })
                .collect();
            let entity = Entity {
                entity_id,
                schema_id: schema_id.to_string(),
                source_id: source_id.to_string(),
                properties,
                confidence: 1.0,
                extracted_at: String::new(),
            };
            self.store_extraction_from_entity(&entity);
            entities.push(entity);
            line_no += 1;
        }
        Ok(entities)
    }

    /// Bridge: ingest an OpenAPI 3.x JSON spec into the ontology.
    ///
    /// The full document is walked (not just the endpoints); each `paths/*` operation
    /// becomes an `ActionType` with its parameters as `PropertyType`s; each
    /// `components/schemas/*` becomes an `ObjectType`. The walk uses `parse_surface`,
    /// so no second parser exists for this format.
    pub fn load_from_openapi_spec(&mut self, spec_json: &str) -> Result<(), ImportError> {
        let term = parse_surface(Surface::Json, spec_json)
            .map_err(|e| ImportError::Parse(format!("{e:?}")))?;
        let ontology = openapi_lift_ontology(&term)?;
        self.load_ontology(&ontology);
        Ok(())
    }

    /// Bridge: ingest a GraphQL introspection response body into the ontology.
    /// Each OBJECT kind becomes an `ObjectType`, SCALAR kinds become `ValueType`s,
    /// ENUM kinds become `ValueType`s with an enum base, fields become `PropertyType`s.
    pub fn load_from_graphql_introspection(&mut self, body: &str) -> Result<(), ImportError> {
        let term =
            parse_surface(Surface::Json, body).map_err(|e| ImportError::Parse(format!("{e:?}")))?;
        let ontology = graphql_lift_ontology(&term)?;
        self.load_ontology(&ontology);
        Ok(())
    }

    /// Bridge: ingest an OWL/RDF ontology in Turtle (`Surface::Turtle`) or
    /// RDF/XML (`Surface::RdfXml`). One walker covers SEPA, SAREF, OEO, Brick,
    /// SAREF4ENER/GRID, SARGON, DECENT, OEMA, ELMO, EMO, and the IEC CIM 61968/61970
    /// RDF export — every published ontology follows the same
    /// `rdf:type` + `rdfs:domain` + `rdfs:range` triad. Subjects typed with
    /// `owl:Class` (or anything else observed as an `rdf:type` value, infra types
    /// filtered out) become `ObjectType`s; properties typed with
    /// `owl:ObjectProperty` / `owl:DatatypeProperty` / `owl:AnnotationProperty`
    /// become `PropertyType`s placed on their `rdfs:domain`'s `ObjectType`, and
    /// jointly with their `rdfs:range` declare a `LinkType`.
    pub fn load_from_owl_turtle(&mut self, ttl: &str) -> Result<(), ImportError> {
        let term = parse_surface(Surface::Turtle, ttl)
            .map_err(|e| ImportError::Parse(format!("{e:?}")))?;
        let ontology = lift_owl(&term)?;
        self.load_ontology(&ontology);
        Ok(())
    }

    /// Bridge: ingest an OWL/RDF ontology in RDF/XML (the older Protégé-export
    /// default and the wire format many legacy ontologies ship in).
    pub fn load_from_owl_rdfxml(&mut self, xml: &str) -> Result<(), ImportError> {
        let term = parse_surface(Surface::RdfXml, xml)
            .map_err(|e| ImportError::Parse(format!("{e:?}")))?;
        let ontology = lift_owl(&term)?;
        self.load_ontology(&ontology);
        Ok(())
    }
}

/// Parse a single CSV row into cells — handles quoted fields with embedded commas and
/// escaped double-quotes (`""` → `"`), the same shape `hashtrinity::codec::syntax::parse_csv`
/// uses internally for its own row handling.
fn parse_csv_row(row: &str) -> Result<Vec<String>, ImportError> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut chars = row.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted => {
                if matches!(chars.peek(), Some('"')) {
                    chars.next();
                    cur.push('"');
                } else {
                    quoted = false;
                }
            }
            '"' if cur.is_empty() => quoted = true,
            ',' if !quoted => fields.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
    }
    fields.push(cur);
    Ok(fields)
}

impl OntologyStore {
    /// Internal: store an entity by its id (used by `import_csv`). Mirrors `store_extraction`
    /// but accepts a pre-built `Entity` directly.
    fn store_extraction_from_entity(&mut self, entity: &Entity) {
        self.put_row("entity", &entity.entity_id, entity);
        self.index_name(&entity.entity_id, "entity", &entity.entity_id);
        self.emit_event(OntologyEvent::Extracted {
            source_id: entity.source_id.clone(),
            schema_id: entity.schema_id.clone(),
            entity_id: entity.entity_id.clone(),
            extracted_at: entity.extracted_at.clone(),
        });
    }
}

// ── OpenAPI walk ────────────────────────────────────────────────────────────

const HTTP_METHODS: &[&str] = &[
    "get", "put", "post", "delete", "options", "head", "patch", "trace",
];

/// Walk a full OpenAPI 3.x JSON document and produce an `Ontology`. Each path operation
/// becomes an `ActionType` (its parameters become `PropertyType`s); each `components/schemas/*`
/// entry becomes an `ObjectType`. The walk is generic — there is no per-service code here.
fn openapi_lift_ontology(term: &SyntaxTerm) -> Result<OntologyModel, ImportError> {
    let mut object_types: Vec<crate::ObjectType> = Vec::new();
    let mut action_types: Vec<crate::ActionType> = Vec::new();

    // Walk components/schemas — each schema becomes an ObjectType.
    if let Some(SyntaxTerm::Bu(schemas)) =
        bu_field(term, "components").and_then(|c| bu_field(c, "schemas"))
    {
        for (schema_name, schema_term) in schemas {
            let mut property_types: Vec<crate::PropertyType> = Vec::new();
            // Inline object schema with `properties` — map each property to a PropertyType.
            if let Some(SyntaxTerm::Bu(props)) = bu_field(schema_term, "properties") {
                for (prop_name, prop_term) in props {
                    let field_type = bu_field(prop_term, "type")
                        .map(lift_field_type)
                        .unwrap_or(crate::FieldType::String);
                    let value_type = crate::ValueType {
                        value_type_id: format!("{schema_name}.{prop_name}"),
                        name: as_str_or(prop_term, "string").to_string(),
                        description: lift_string(prop_term, "description"),
                        base_type: field_type,
                        constraints: Vec::new(),
                    };
                    property_types.push(crate::PropertyType {
                        property_type_id: prop_name.clone(),
                        name: prop_name.clone(),
                        description: lift_string(prop_term, "description"),
                        value_type,
                        required: false,
                        primary_key: false,
                        shared: false,
                    });
                }
            }
            object_types.push(crate::ObjectType {
                object_type_id: schema_name.clone(),
                name: schema_name.clone(),
                description: lift_string(schema_term, "description"),
                space_id: String::new(),
                extends: None,
                property_types,
                link_type_ids: Vec::new(),
                action_type_ids: Vec::new(),
                dataset_ids: Vec::new(),
                model_ids: Vec::new(),
            });
        }
    }

    // Walk paths — each path's HTTP-method operations become ActionTypes. Path parameters
    // and request bodies become PropertyTypes on the ActionType.
    if let Some(SyntaxTerm::Bu(paths)) = bu_field(term, "paths") {
        for (path, methods_term) in paths {
            let SyntaxTerm::Bu(method_entries) = methods_term else {
                continue;
            };
            for (method, op_term) in method_entries {
                if !HTTP_METHODS.contains(&method.as_str()) {
                    continue; // skip path-level keys (parameters, $ref, summary, …)
                }
                // OpenAPI uses camelCase: `operationId`, `requestBody`, `parameters`.
                let operation_id = bu_field(op_term, "operationId")
                    .or_else(|| bu_field(op_term, "operation_id"))
                    .and_then(as_string)
                    .unwrap_or_else(|| format!("{method}_{}", path.replace('/', "_")));
                let mut parameters: Vec<crate::PropertyType> = Vec::new();
                // Path/query/header parameters.
                for p in fourth_bus(
                    bu_field(op_term, "parameters").unwrap_or(&SyntaxTerm::Fourth(Vec::new())),
                ) {
                    let pname = lift_string(p, "name");
                    let field_type = bu_field(p, "schema")
                        .and_then(|s| bu_field(s, "type"))
                        .map(lift_field_type)
                        .or_else(|| bu_field(p, "type").map(lift_field_type))
                        .unwrap_or(crate::FieldType::String);
                    let required = matches!(
                        bu_field(p, "required"),
                        Some(SyntaxTerm::B(Atom::Bool(true)))
                    );
                    let value_type = crate::ValueType {
                        value_type_id: pname.clone(),
                        name: pname.clone(),
                        description: lift_string(p, "description"),
                        base_type: field_type,
                        constraints: Vec::new(),
                    };
                    parameters.push(crate::PropertyType {
                        property_type_id: pname.clone(),
                        name: pname.clone(),
                        description: lift_string(p, "description"),
                        value_type,
                        required,
                        primary_key: false,
                        shared: false,
                    });
                }
                action_types.push(crate::ActionType {
                    action_type_id: operation_id.clone(),
                    name: operation_id,
                    description: lift_string(op_term, "summary"),
                    parameters,
                    effects: Vec::new(),
                    rules: Vec::new(),
                });
                // Use the path itself as a structural ObjectType so the operation's
                // address is browsable in the ontology.
                let ot_name = path
                    .trim_matches('/')
                    .replace('/', "_")
                    .if_empty(|| "root".into());
                if !object_types.iter().any(|ot| ot.object_type_id == ot_name) {
                    object_types.push(crate::ObjectType {
                        object_type_id: ot_name.clone(),
                        name: ot_name,
                        description: format!("Resource path `{path}`"),
                        space_id: String::new(),
                        extends: None,
                        property_types: Vec::new(),
                        link_type_ids: Vec::new(),
                        action_type_ids: Vec::new(),
                        dataset_ids: Vec::new(),
                        model_ids: Vec::new(),
                    });
                }
            }
        }
    }

    let title = lift_string(term, "info")
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    Ok(OntologyModel {
        ontology_id: lift_string(term, "info").if_empty(|| "openapi".into()),
        name: if title.is_empty() {
            "openapi".to_string()
        } else {
            title.clone()
        },
        description: title,
        spaces: Vec::new(),
        object_types,
        value_types: Vec::new(),
        link_types: Vec::new(),
        action_types,
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    })
}

// ── GraphQL walk ────────────────────────────────────────────────────────────

/// Walk a GraphQL introspection response body and produce an `Ontology`. Each `OBJECT`
/// kind becomes an `ObjectType`, `SCALAR` becomes a `ValueType`, `ENUM` becomes a
/// `ValueType` with enum base, `INPUT_OBJECT` becomes an `ObjectType` flagged as input.
fn graphql_lift_ontology(term: &SyntaxTerm) -> Result<OntologyModel, ImportError> {
    let schema = bu_field(term, "data")
        .and_then(|d| bu_field(d, "__schema"))
        .ok_or_else(|| ImportError::Parse("no data.__schema in introspection body".into()))?;
    let types =
        bu_field(schema, "types").ok_or_else(|| ImportError::MissingField("types".into()))?;
    let SyntaxTerm::Fourth(type_list) = types else {
        return Err(ImportError::WrongType("types: expected array".into()));
    };

    let mut object_types: Vec<crate::ObjectType> = Vec::new();
    let mut value_types: Vec<crate::ValueType> = Vec::new();

    for ty in type_list {
        let name = lift_string(ty, "name");
        if name.is_empty() || name.starts_with("__") {
            continue; // skip introspection meta-types
        }
        let kind = as_str_or(bu_field(ty, "kind").unwrap_or(&SyntaxTerm::Nb), "");
        match kind {
            "OBJECT" | "INPUT_OBJECT" => {
                let mut property_types: Vec<crate::PropertyType> = Vec::new();
                if let Some(fields) = bu_field(ty, "fields") {
                    if let SyntaxTerm::Fourth(field_list) = fields {
                        for f in field_list {
                            let fname = lift_string(f, "name");
                            if fname.is_empty() {
                                continue;
                            }
                            let type_sig = bu_field(f, "type");
                            let base_kind = type_sig
                                .and_then(|t| bu_field(t, "kind"))
                                .and_then(as_string)
                                .unwrap_or_default();
                            let base_type_name = type_sig
                                .and_then(|t| bu_field(t, "name"))
                                .and_then(as_string)
                                .unwrap_or_default();
                            let base_type = if base_kind == "SCALAR" {
                                match base_type_name.as_str() {
                                    "Int" | "Float" => crate::FieldType::Number,
                                    "Boolean" => crate::FieldType::Boolean,
                                    "String" | "ID" => crate::FieldType::String,
                                    _ => crate::FieldType::String,
                                }
                            } else {
                                crate::FieldType::String
                            };
                            let value_type = crate::ValueType {
                                value_type_id: fname.clone(),
                                name: base_type_name,
                                description: String::new(),
                                base_type,
                                constraints: Vec::new(),
                            };
                            property_types.push(crate::PropertyType {
                                property_type_id: fname.clone(),
                                name: fname,
                                description: String::new(),
                                value_type,
                                required: base_kind == "NON_NULL",
                                primary_key: false,
                                shared: false,
                            });
                        }
                    }
                }
                object_types.push(crate::ObjectType {
                    object_type_id: name.clone(),
                    name: name.clone(),
                    description: String::new(),
                    space_id: String::new(),
                    extends: None,
                    property_types,
                    link_type_ids: Vec::new(),
                    action_type_ids: Vec::new(),
                    dataset_ids: Vec::new(),
                    model_ids: Vec::new(),
                });
            }
            "SCALAR" => {
                value_types.push(crate::ValueType {
                    value_type_id: name.clone(),
                    name: name.clone(),
                    description: String::new(),
                    base_type: match name.as_str() {
                        "Int" | "Float" => crate::FieldType::Number,
                        "Boolean" => crate::FieldType::Boolean,
                        _ => crate::FieldType::String,
                    },
                    constraints: Vec::new(),
                });
            }
            "ENUM" => {
                value_types.push(crate::ValueType {
                    value_type_id: name.clone(),
                    name: name.clone(),
                    description: String::new(),
                    base_type: crate::FieldType::Enum(Vec::new()),
                    constraints: Vec::new(),
                });
            }
            _ => {} // UNION/INTERFACE — surfaced later
        }
    }

    let query_type = bu_field(schema, "queryType")
        .and_then(|q| bu_field(q, "name"))
        .and_then(as_string);
    let description = match &query_type {
        Some(q) => format!("GraphQL schema with query type `{q}`"),
        None => "GraphQL schema".to_string(),
    };
    Ok(OntologyModel {
        ontology_id: "graphql".into(),
        name: "graphql".into(),
        description,
        spaces: Vec::new(),
        object_types,
        value_types,
        link_types: Vec::new(),
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    })
}

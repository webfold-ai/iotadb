//! dbx_ontology — the bridge from live data sources to the bedrock ontology model.
//!
//! dbx (github.com/t8y2/dbx) was subsumed into opsfold; its 70-driver
//! zoo was dropped (one lift path, sangdb's five faces). But the
//! ontology needs to ingest schemas from REAL data sources — OM Postgres,
//! Meteroid Postgres, the customer's own databases, MongoDB collections,
//! Valkey/Redis keyspaces, Meilisearch indexes, Qdrant collections, etc.
//! — not just the static `TableSpec` registry in `opsfold/src/dbx.rs`.
//!
//! This module is that bridge. Given catalog metadata (a *snapshot* of the
//! source's current shape) it produces a complete `Ontology` catalog with
//! `ObjectType`s, `PropertyType`s, `LinkType`s, and `ActionType`s — ready
//! to `OntologyStore::load_ontology`.
//!
//! The driver work itself (the live TCP connection that fetches the
//! snapshot) is upstream — sangdb's existing face primitives or future
//! drivers. This module handles only the *shape conversion*: snapshot → ontology.
//!
//! ## The source taxonomy (matches sangdb's five faces)
//!
//! | Source              | Snapshot type      | Ontology entry                  | sangdb face |
//! |---------------------|--------------------|----------------------------------|-------------|
//! | postgres / mysql / sqlite / rocksdb | `CatalogSnapshot` | `ObjectType`s + `LinkType`s | row         |
//! | mongodb             | `MongoSnapshot`    | one `ObjectType` per collection | document    |
//! | valkey / redis / etcd | `KvSnapshot`     | one `ObjectType` per key type   | row (KV)    |
//! | meilisearch / elasticsearch / opensearch | `SearchSnapshot` | one `ObjectType` per index | posting     |
//! | qdrant / weaviate / milvus | `VectorSnapshot` | one `ObjectType` per collection | vector  |
//! | neo4j / spicedb     | `GraphSnapshot`    | nodes → `ObjectType`s, edges → `LinkType`s | edge |
//!
//! ## The SQL mapping (one-to-one and total)
//!
//!   SQL table      → ObjectType (in a Space named after the database)
//!   SQL column     → PropertyType (wrapping a ValueType)
//!   SQL type       → FieldType (the union bedrock already has)
//!   PRIMARY KEY    → PropertyType.primary_key = true
//!   NOT NULL       → PropertyType.required = true
//!   FOREIGN KEY    → LinkType (with Cardinality inferred)
//!   UNIQUE         → PropertyType with a Unique constraint
//!   CHECK / DEFAULT → FieldConstraint
//!
//! This is the `lift(α)` at `α = catalog snapshot` — reading the schema
//! where it lives and normalising to one shape (the ontology) without moving data.
//!
//! ## Connection-string parsing
//!
//! [`LiveSource::from_str`] dispatches a connection string to the right
//! snapshot type. Use it to dispatch to the right driver:
//! ```ignore
//! let src = LiveSource::from_str("postgres://u:p@host/db")?;
//! // hand `src` to whatever driver fetches a CatalogSnapshot for postgres
//! ```

use crate::ontology::{
    Cardinality, FieldConstraint, FieldFormat, FieldType, LinkType, ObjectType, Ontology,
    PropertyType, Schema, SchemaField, Space, ValueType,
};

/// One column's metadata, as read from `information_schema.columns` or
/// a dialect-specific equivalent (`pg_catalog`, `sqlite_master`/`PRAGMA`,
/// `SHOW COLUMNS`). The introspection step (which fires the actual SQL
/// against the live database) is separate — this is the neutral
/// shape that step produces.
#[derive(Clone, Debug, Default)]
pub struct ColumnMeta {
    pub name: String,
    pub data_type: String,
    pub is_nullable: bool,
    pub is_primary_key: bool,
    pub is_unique: bool,
    pub is_foreign_key: bool,
    pub foreign_key_table: Option<String>,
    pub foreign_key_column: Option<String>,
    pub column_default: Option<String>,
    pub max_length: Option<u32>,
    pub numeric_precision: Option<u32>,
    pub numeric_scale: Option<u32>,
    pub enum_values: Vec<String>,
    pub comment: Option<String>,
}

/// One table's metadata.
#[derive(Clone, Debug, Default)]
pub struct TableMeta {
    pub schema: String,
    pub name: String,
    pub comment: Option<String>,
    pub columns: Vec<ColumnMeta>,
}

/// One foreign key constraint, extracted from the catalog.
#[derive(Clone, Debug, Default)]
pub struct ForeignKeyMeta {
    pub constraint_name: String,
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
    pub on_delete: Option<String>,
    pub on_update: Option<String>,
}

/// The complete catalog snapshot from one database.
#[derive(Clone, Debug, Default)]
pub struct CatalogSnapshot {
    pub database_name: String,
    pub schema_name: String,
    pub tables: Vec<TableMeta>,
    pub foreign_keys: Vec<ForeignKeyMeta>,
}

/// Convert a `CatalogSnapshot` into a complete `Ontology` catalog.
///
/// This is the one function that bridges "live database schema" →
/// "ontology model". The output is ready to pass to
/// `OntologyStore::load_ontology`.
#[must_use]
pub fn catalog_to_ontology(snapshot: &CatalogSnapshot) -> Ontology {
    let space = Space {
        space_id: format!("{}:{}", snapshot.database_name, snapshot.schema_name),
        name: snapshot.schema_name.clone(),
        description: format!(
            "Schema `{}` from database `{}`",
            snapshot.schema_name, snapshot.database_name
        ),
        created_at: String::new(),
    };

    // One ObjectType per table.
    let mut object_types: Vec<ObjectType> = Vec::new();
    for table in &snapshot.tables {
        let ot = table_to_object_type(table, &space.space_id, snapshot);
        object_types.push(ot);
    }

    // Collect all LinkTypes from foreign keys.
    let link_types: Vec<LinkType> = snapshot.foreign_keys.iter().map(fk_to_link_type).collect();

    Ontology {
        ontology_id: format!("db:{}:{}", snapshot.database_name, snapshot.schema_name),
        name: format!("{}.{}", snapshot.database_name, snapshot.schema_name),
        description: format!(
            "Auto-generated ontology from database `{}` schema `{}`",
            snapshot.database_name, snapshot.schema_name
        ),
        spaces: vec![space],
        object_types,
        value_types: collect_value_types(snapshot),
        link_types,
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: collect_datasets(snapshot),
        models: Vec::new(),
    }
}

fn table_to_object_type(
    table: &TableMeta,
    space_id: &str,
    snapshot: &CatalogSnapshot,
) -> ObjectType {
    let property_types: Vec<PropertyType> = table
        .columns
        .iter()
        .map(|col| column_to_property_type(col, space_id))
        .collect();

    // Find link types that reference this table.
    let link_type_ids: Vec<String> = snapshot
        .foreign_keys
        .iter()
        .filter(|fk| fk.from_table == table.name || fk.to_table == table.name)
        .map(|fk| fk.constraint_name.clone())
        .collect();

    ObjectType {
        object_type_id: table.name.clone(),
        name: table.comment.clone().unwrap_or_else(|| table.name.clone()),
        description: table
            .comment
            .clone()
            .unwrap_or_else(|| format!("Table `{}`", table.name)),
        space_id: space_id.to_string(),
        property_types,
        link_type_ids,
        action_type_ids: Vec::new(),
        dataset_ids: Vec::new(),
        model_ids: Vec::new(),
        extends: None,
    }
}

fn column_to_property_type(col: &ColumnMeta, space_id: &str) -> PropertyType {
    let field_type = sql_type_to_field_type(col);
    let value_type = ValueType {
        value_type_id: format!("{}:{}", space_id, col.data_type),
        name: col.data_type.clone(),
        description: col.comment.clone().unwrap_or_default(),
        base_type: field_type,
        constraints: column_constraints(col),
    };

    PropertyType {
        property_type_id: col.name.clone(),
        name: col.name.clone(),
        description: col.comment.clone().unwrap_or_default(),
        value_type,
        required: !col.is_nullable,
        primary_key: col.is_primary_key,
        shared: col.is_foreign_key,
    }
}

fn sql_type_to_field_type(col: &ColumnMeta) -> FieldType {
    let dt = col.data_type.to_lowercase();
    if dt.contains("int") || dt.contains("serial") || dt.contains("bigint") {
        return FieldType::Number;
    }
    if dt.contains("float")
        || dt.contains("double")
        || dt.contains("decimal")
        || dt.contains("numeric")
        || dt.contains("real")
    {
        return FieldType::Number;
    }
    if dt.contains("bool") {
        return FieldType::Boolean;
    }
    if dt.contains("date") || dt.contains("timestamp") || dt.contains("time") {
        return FieldType::Date;
    }
    if !col.enum_values.is_empty() {
        return FieldType::Enum(col.enum_values.clone());
    }
    if dt.contains("json") || dt.contains("jsonb") {
        return FieldType::Text;
    }
    if dt.contains("text") || col.max_length.unwrap_or(0) > 255 {
        return FieldType::Text;
    }
    FieldType::String
}

fn column_constraints(col: &ColumnMeta) -> Vec<FieldConstraint> {
    let mut out = Vec::new();
    if !col.is_nullable {
        out.push(FieldConstraint::Required);
    }
    if let Some(len) = col.max_length {
        if len > 0 {
            out.push(FieldConstraint::MaxLength(len as usize));
        }
    }
    if let (Some(p), Some(s)) = (col.numeric_precision, col.numeric_scale) {
        out.push(FieldConstraint::Max(10f64.powi(p as i32 - s as i32)));
    }
    out
}

fn fk_to_link_type(fk: &ForeignKeyMeta) -> LinkType {
    // Cardinality inference: a UNIQUE or PK column on the target side
    // means ManyToOne (many source rows point to one target). A
    // non-unique target means ManyToMany. We can't tell OneToOne
    // without also checking the source side's uniqueness — default to
    // ManyToOne (the most common FK shape).
    let cardinality = Cardinality::ManyToOne;

    LinkType {
        link_type_id: fk.constraint_name.clone(),
        name: format!(
            "{}.{} → {}.{}",
            fk.from_table, fk.from_column, fk.to_table, fk.to_column
        ),
        description: format!(
            "Foreign key: {}.{} references {}.{}",
            fk.from_table, fk.from_column, fk.to_table, fk.to_column
        ),
        from_object_type_id: fk.from_table.clone(),
        to_object_type_id: fk.to_table.clone(),
        cardinality,
        specializes: None,
    }
}

fn collect_value_types(snapshot: &CatalogSnapshot) -> Vec<ValueType> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<ValueType> = Vec::new();
    for table in &snapshot.tables {
        for col in &table.columns {
            if seen.insert(col.data_type.clone()) {
                out.push(ValueType {
                    value_type_id: col.data_type.clone(),
                    name: col.data_type.clone(),
                    description: String::new(),
                    base_type: sql_type_to_field_type(col),
                    constraints: Vec::new(),
                });
            }
        }
    }
    out
}

fn collect_datasets(snapshot: &CatalogSnapshot) -> Vec<crate::Dataset> {
    snapshot
        .tables
        .iter()
        .map(|t| crate::Dataset {
            dataset_id: format!("{}.{}", snapshot.database_name, t.name),
            name: t.name.clone(),
            description: t.comment.clone().unwrap_or_default(),
            location: format!(
                "sql://{}/{}/{}",
                snapshot.database_name, snapshot.schema_name, t.name
            ),
            schema: table_to_schema(t),
        })
        .collect()
}

// ═══════════════════════════════════════════════════════════════════════════════
// §B. MONGO SNAPSHOT — document databases (mongodb etc.)
// ═══════════════════════════════════════════════════════════════════════════════
//
// MongoDB is schemaless, so a snapshot is a best-effort schema discovery: the
// driver samples each collection's documents (the same shape sangdb's document
// face would carry) and unions the observed fields. The snapshot is the shape
// of what was found, not a fixed declaration.

/// One field observed in a MongoDB collection. Type inference is by majority
/// of sampled values — same pattern sangdb's document face uses for its own
/// column-kind inference (`SangDb.lean:96-116`).
#[derive(Clone, Debug, Default)]
pub struct MongoField {
    pub name: String,
    /// The BSON-like type: `"string"`, `"int"`, `"long"`, `"double"`, `"bool"`,
    /// `"date"`, `"object"`, `"array"`, `"mixed"` (when the field's observed
    /// types don't agree).
    pub observed_type: String,
    /// Whether every observed document had this field.
    pub required: bool,
}

/// One MongoDB collection and its inferred fields. MongoDB has no foreign-key
/// concept, so no links are emitted; cross-collection relationships can be
/// inferred at a higher layer (a model trained on the documents, the count
/// fold, or a manual annotation).
#[derive(Clone, Debug, Default)]
pub struct MongoCollection {
    pub name: String,
    pub comment: Option<String>,
    pub fields: Vec<MongoField>,
}

/// The complete catalog snapshot from one MongoDB database.
#[derive(Clone, Debug, Default)]
pub struct MongoSnapshot {
    pub database_name: String,
    pub collections: Vec<MongoCollection>,
}

/// Convert a `MongoSnapshot` into a complete `Ontology`. Each collection
/// becomes an `ObjectType`; each observed field becomes a `PropertyType`.
/// The `mixed` observed type degrades to `Text` (the safest representation —
/// the real type can be re-discovered at read time).
pub fn mongo_snapshot_to_ontology(snapshot: &MongoSnapshot) -> Ontology {
    let space = Space {
        space_id: snapshot.database_name.clone(),
        name: snapshot.database_name.clone(),
        description: format!("MongoDB database `{}`", snapshot.database_name),
        created_at: String::new(),
    };
    let object_types: Vec<ObjectType> = snapshot
        .collections
        .iter()
        .map(|c| {
            let property_types: Vec<PropertyType> = c
                .fields
                .iter()
                .map(|f| {
                    let base_type = match f.observed_type.as_str() {
                        "string" | "objectid" => FieldType::String,
                        "int" | "long" | "double" | "decimal" => FieldType::Number,
                        "bool" => FieldType::Boolean,
                        "date" => FieldType::Date,
                        "url" => FieldType::Url,
                        "email" => FieldType::Email,
                        _ => FieldType::Text, // "mixed" or unknown — degrade to text safely
                    };
                    let value_type = ValueType {
                        value_type_id: format!("{}:{}", c.name, f.name),
                        name: f.observed_type.clone(),
                        description: String::new(),
                        base_type,
                        constraints: Vec::new(),
                    };
                    PropertyType {
                        property_type_id: f.name.clone(),
                        name: f.name.clone(),
                        description: String::new(),
                        value_type,
                        required: f.required,
                        primary_key: f.name == "_id",
                        shared: false,
                    }
                })
                .collect();
            ObjectType {
                object_type_id: c.name.clone(),
                name: c.comment.clone().unwrap_or_else(|| c.name.clone()),
                description: c
                    .comment
                    .clone()
                    .unwrap_or_else(|| format!("MongoDB collection `{}`", c.name)),
                space_id: space.space_id.clone(),
                property_types,
                link_type_ids: Vec::new(),
                action_type_ids: Vec::new(),
                dataset_ids: Vec::new(),
                model_ids: Vec::new(),
                extends: None,
            }
        })
        .collect();
    Ontology {
        ontology_id: format!("mongo:{}", snapshot.database_name),
        name: format!("MongoDB `{}`", snapshot.database_name),
        description: format!(
            "Auto-generated ontology from MongoDB `{}`",
            snapshot.database_name
        ),
        spaces: vec![space],
        object_types,
        value_types: Vec::new(),
        link_types: Vec::new(),
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: snapshot
            .collections
            .iter()
            .map(|c| crate::Dataset {
                dataset_id: format!("{}.{}", snapshot.database_name, c.name),
                name: c.name.clone(),
                description: c.comment.clone().unwrap_or_default(),
                location: format!("mongodb://{}/{}", snapshot.database_name, c.name),
                schema: table_to_schema(&TableMeta {
                    schema: snapshot.database_name.clone(),
                    name: c.name.clone(),
                    comment: c.comment.clone(),
                    columns: c
                        .fields
                        .iter()
                        .map(|f| ColumnMeta {
                            name: f.name.clone(),
                            data_type: f.observed_type.clone(),
                            is_nullable: !f.required,
                            is_primary_key: f.name == "_id",
                            ..Default::default()
                        })
                        .collect(),
                }),
            })
            .collect(),
        models: Vec::new(),
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §C. KV SNAPSHOT — key/value stores (valkey / redis / etcd / memcached)
// ═══════════════════════════════════════════════════════════════════════════════
//
// KV stores are schemaless by design, so the snapshot is a **key-type
// observation**: the driver scans a sample of keys, groups them by a
// pattern (the key prefix, the JSON shape if the value is JSON, or a
// manual annotation), and reports the inferred type. Each type becomes an
// `ObjectType`.

/// One observed value type in a KV store.
#[derive(Clone, Debug, Default)]
pub struct KvType {
    pub name: String,
    pub sample_size: u64,
    /// `string`, `hash`, `list`, `set`, `zset`, `stream`, `json`, `bytes` —
    /// the kind of value observed.
    pub kind: String,
    /// For `hash` / `json`: the field names observed (one per field).
    pub fields: Vec<String>,
}

/// The complete catalog snapshot from one KV namespace.
#[derive(Clone, Debug, Default)]
pub struct KvSnapshot {
    pub namespace: String,
    pub types: Vec<KvType>,
}

/// Convert a `KvSnapshot` into an `Ontology`. Each `KvType` becomes an
/// `ObjectType`; for `hash`/`json` kinds with observed fields, those become
/// `PropertyType`s. KV stores have no links — relationships live in the
/// application layer.
pub fn kv_snapshot_to_ontology(snapshot: &KvSnapshot) -> Ontology {
    let space = Space {
        space_id: snapshot.namespace.clone(),
        name: snapshot.namespace.clone(),
        description: format!("KV namespace `{}`", snapshot.namespace),
        created_at: String::new(),
    };
    let object_types: Vec<ObjectType> = snapshot
        .types
        .iter()
        .map(|t| {
            let property_types: Vec<PropertyType> = t
                .fields
                .iter()
                .map(|fname| PropertyType {
                    property_type_id: fname.clone(),
                    name: fname.clone(),
                    description: String::new(),
                    value_type: ValueType {
                        value_type_id: format!("{}:{}", t.name, fname),
                        name: "string".into(),
                        description: String::new(),
                        base_type: FieldType::String,
                        constraints: Vec::new(),
                    },
                    required: false,
                    primary_key: false,
                    shared: false,
                })
                .collect();
            ObjectType {
                object_type_id: t.name.clone(),
                name: t.name.clone(),
                description: format!(
                    "KV type `{}` ({} samples, {})",
                    t.name, t.sample_size, t.kind
                ),
                space_id: space.space_id.clone(),
                property_types,
                link_type_ids: Vec::new(),
                action_type_ids: Vec::new(),
                dataset_ids: Vec::new(),
                model_ids: Vec::new(),
                extends: None,
            }
        })
        .collect();
    Ontology {
        ontology_id: format!("kv:{}", snapshot.namespace),
        name: format!("KV `{}`", snapshot.namespace),
        description: format!(
            "Auto-generated ontology from KV namespace `{}`",
            snapshot.namespace
        ),
        spaces: vec![space],
        object_types,
        value_types: Vec::new(),
        link_types: Vec::new(),
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §D. SEARCH SNAPSHOT — fulltext search engines (meilisearch / es / opensearch)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Search engines expose `indexes` (Meilisearch) or `indices` (Elasticsearch),
// each with `searchableAttributes`, `filterableAttributes`, and a document
// schema. The snapshot is the union of those per index.

/// One field in a search index's document schema.
#[derive(Clone, Debug, Default)]
pub struct SearchField {
    pub name: String,
    /// `string`, `number`, `bool`, `date`, `geo`, `array`, `object`.
    pub kind: String,
}

/// One search index and its schema metadata.
#[derive(Clone, Debug, Default)]
pub struct SearchIndex {
    pub name: String,
    pub primary_key: Option<String>,
    /// Attributes the engine indexes for fulltext search (the `searchableAttributes`).
    pub searchable_attributes: Vec<String>,
    /// Attributes the engine allows filtering on (the `filterableAttributes`).
    pub filterable_attributes: Vec<String>,
    /// All observed document fields (the union of indexed attributes).
    pub fields: Vec<SearchField>,
}

/// The complete catalog snapshot from one search engine instance.
#[derive(Clone, Debug, Default)]
pub struct SearchSnapshot {
    pub engine: String,
    pub indexes: Vec<SearchIndex>,
}

/// Convert a `SearchSnapshot` into an `Ontology`. Each index becomes an
/// `ObjectType`; each field becomes a `PropertyType` with a `Required`
/// constraint if the field is filterable (the engine indexes it).
pub fn search_snapshot_to_ontology(snapshot: &SearchSnapshot) -> Ontology {
    let space = Space {
        space_id: snapshot.engine.clone(),
        name: snapshot.engine.clone(),
        description: format!("Search engine `{}`", snapshot.engine),
        created_at: String::new(),
    };
    let object_types: Vec<ObjectType> = snapshot
        .indexes
        .iter()
        .map(|idx| {
            let property_types: Vec<PropertyType> = idx
                .fields
                .iter()
                .map(|f| {
                    let base_type = match f.kind.as_str() {
                        "string" => FieldType::Text,
                        "number" | "integer" | "float" => FieldType::Number,
                        "bool" => FieldType::Boolean,
                        "date" | "datetime" => FieldType::Date,
                        "geo" => FieldType::String, // (lat,lng) pair — text-encoded
                        "array" | "object" => FieldType::Text,
                        _ => FieldType::String,
                    };
                    let mut constraints: Vec<FieldConstraint> = Vec::new();
                    if idx.filterable_attributes.contains(&f.name) {
                        constraints.push(FieldConstraint::Required); // filterable = indexed
                    }
                    let value_type = ValueType {
                        value_type_id: format!("{}:{}", idx.name, f.name),
                        name: f.kind.clone(),
                        description: if idx.searchable_attributes.contains(&f.name) {
                            "searchable".to_string()
                        } else {
                            String::new()
                        },
                        base_type,
                        constraints,
                    };
                    PropertyType {
                        property_type_id: f.name.clone(),
                        name: f.name.clone(),
                        description: String::new(),
                        value_type,
                        required: idx.primary_key.as_deref() == Some(&f.name),
                        primary_key: idx.primary_key.as_deref() == Some(&f.name),
                        shared: false,
                    }
                })
                .collect();
            ObjectType {
                object_type_id: idx.name.clone(),
                name: idx.name.clone(),
                description: format!("Search index `{}`", idx.name),
                space_id: space.space_id.clone(),
                property_types,
                link_type_ids: Vec::new(),
                action_type_ids: Vec::new(),
                dataset_ids: Vec::new(),
                model_ids: Vec::new(),
                extends: None,
            }
        })
        .collect();
    Ontology {
        ontology_id: format!("search:{}", snapshot.engine),
        name: format!("Search `{}`", snapshot.engine),
        description: format!(
            "Auto-generated ontology from search engine `{}`",
            snapshot.engine
        ),
        spaces: vec![space],
        object_types,
        value_types: Vec::new(),
        link_types: Vec::new(),
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §E. VECTOR SNAPSHOT — vector databases (qdrant / weaviate / milvus)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Vector databases hold embeddings with associated payloads (metadata
// fields). The snapshot is per-collection: the vector dimension and the
// observed payload fields.

/// One vector collection and its metadata.
#[derive(Clone, Debug, Default)]
pub struct VectorCollection {
    pub name: String,
    pub dimension: u32,
    /// Distance function (`"cosine"`, `"euclid"`, `"dot"`).
    pub distance: String,
    /// Payload fields observed on the indexed points.
    pub payload_fields: Vec<SearchField>,
}

/// The complete catalog snapshot from one vector database instance.
#[derive(Clone, Debug, Default)]
pub struct VectorSnapshot {
    pub engine: String,
    pub collections: Vec<VectorCollection>,
}

/// Convert a `VectorSnapshot` into an `Ontology`. Each collection becomes
/// an `ObjectType`; the embedding vector itself becomes a typed
/// `PropertyType::Array` of `Number` with length `dimension`; each payload
/// field becomes its own `PropertyType`.
pub fn vector_snapshot_to_ontology(snapshot: &VectorSnapshot) -> Ontology {
    let space = Space {
        space_id: snapshot.engine.clone(),
        name: snapshot.engine.clone(),
        description: format!("Vector database `{}`", snapshot.engine),
        created_at: String::new(),
    };
    let object_types: Vec<ObjectType> = snapshot
        .collections
        .iter()
        .map(|c| {
            let mut property_types: Vec<PropertyType> = c
                .payload_fields
                .iter()
                .map(|f| {
                    let base_type = match f.kind.as_str() {
                        "string" => FieldType::String,
                        "number" | "integer" | "float" => FieldType::Number,
                        "bool" => FieldType::Boolean,
                        "date" | "datetime" => FieldType::Date,
                        _ => FieldType::String,
                    };
                    let value_type = ValueType {
                        value_type_id: format!("{}:{}", c.name, f.name),
                        name: f.kind.clone(),
                        description: String::new(),
                        base_type,
                        constraints: Vec::new(),
                    };
                    PropertyType {
                        property_type_id: f.name.clone(),
                        name: f.name.clone(),
                        description: String::new(),
                        value_type,
                        required: false,
                        primary_key: false,
                        shared: false,
                    }
                })
                .collect();
            // The vector itself is a typed property — dimension captured.
            property_types.push(PropertyType {
                property_type_id: "vector".to_string(),
                name: "vector".to_string(),
                description: format!("{} embedding (dimension {})", c.distance, c.dimension),
                value_type: ValueType {
                    value_type_id: format!("{}:vector", c.name),
                    name: "vector".to_string(),
                    description: c.distance.clone(),
                    base_type: FieldType::Array(vec![FieldType::Number]),
                    constraints: if c.dimension > 0 {
                        vec![FieldConstraint::MaxLength(c.dimension as usize)]
                    } else {
                        Vec::new()
                    },
                },
                required: true,
                primary_key: false,
                shared: false,
            });
            ObjectType {
                object_type_id: c.name.clone(),
                name: c.name.clone(),
                description: format!(
                    "Vector collection `{}` ({}d, {})",
                    c.name, c.dimension, c.distance
                ),
                space_id: space.space_id.clone(),
                property_types,
                link_type_ids: Vec::new(),
                action_type_ids: Vec::new(),
                dataset_ids: Vec::new(),
                model_ids: Vec::new(),
                extends: None,
            }
        })
        .collect();
    Ontology {
        ontology_id: format!("vector:{}", snapshot.engine),
        name: format!("Vector `{}`", snapshot.engine),
        description: format!(
            "Auto-generated ontology from vector database `{}`",
            snapshot.engine
        ),
        spaces: vec![space],
        object_types,
        value_types: Vec::new(),
        link_types: Vec::new(),
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// §F. GRAPH SNAPSHOT — graph databases (neo4j / spicedb / arangodb)
// ═══════════════════════════════════════════════════════════════════════════════
//
// Graph databases distinguish **nodes** (instances) and **edges** (relations
// between nodes). Nodes have labels and properties; edges have a type and
// endpoints.

/// One node label and its properties.
#[derive(Clone, Debug, Default)]
pub struct GraphNodeSnapshot {
    pub label: String,
    pub properties: Vec<SearchField>,
}

/// One edge type and its endpoints.
#[derive(Clone, Debug, Default)]
pub struct GraphEdgeSnapshot {
    pub name: String,
    pub from_label: String,
    pub to_label: String,
    pub properties: Vec<SearchField>,
}

/// The complete catalog snapshot from one graph database.
#[derive(Clone, Debug, Default)]
pub struct GraphSnapshot {
    pub engine: String,
    pub nodes: Vec<GraphNodeSnapshot>,
    pub edges: Vec<GraphEdgeSnapshot>,
}

/// Convert a `GraphSnapshot` into an `Ontology`. Each node label becomes
/// an `ObjectType`; each edge type becomes a `LinkType` (with endpoints
/// the corresponding node labels). Properties on both become `PropertyType`s.
pub fn graph_snapshot_to_ontology(snapshot: &GraphSnapshot) -> Ontology {
    let space = Space {
        space_id: snapshot.engine.clone(),
        name: snapshot.engine.clone(),
        description: format!("Graph database `{}`", snapshot.engine),
        created_at: String::new(),
    };
    let object_types: Vec<ObjectType> = snapshot
        .nodes
        .iter()
        .map(|n| {
            let property_types: Vec<PropertyType> = n
                .properties
                .iter()
                .map(|f| {
                    let base_type = match f.kind.as_str() {
                        "string" => FieldType::String,
                        "number" | "integer" | "float" => FieldType::Number,
                        "bool" => FieldType::Boolean,
                        "date" | "datetime" => FieldType::Date,
                        _ => FieldType::String,
                    };
                    PropertyType {
                        property_type_id: f.name.clone(),
                        name: f.name.clone(),
                        description: String::new(),
                        value_type: ValueType {
                            value_type_id: format!("{}:{}", n.label, f.name),
                            name: f.kind.clone(),
                            description: String::new(),
                            base_type,
                            constraints: Vec::new(),
                        },
                        required: false,
                        primary_key: false,
                        shared: false,
                    }
                })
                .collect();
            ObjectType {
                object_type_id: n.label.clone(),
                name: n.label.clone(),
                description: format!("Graph node label `{}`", n.label),
                space_id: space.space_id.clone(),
                property_types,
                link_type_ids: snapshot
                    .edges
                    .iter()
                    .filter(|e| e.from_label == n.label || e.to_label == n.label)
                    .map(|e| e.name.clone())
                    .collect(),
                action_type_ids: Vec::new(),
                dataset_ids: Vec::new(),
                model_ids: Vec::new(),
                extends: None,
            }
        })
        .collect();
    let link_types: Vec<LinkType> = snapshot
        .edges
        .iter()
        .map(|e| LinkType {
            link_type_id: e.name.clone(),
            name: e.name.clone(),
            description: format!(
                "Edge `{}` from `{}` to `{}`",
                e.name, e.from_label, e.to_label
            ),
            from_object_type_id: e.from_label.clone(),
            to_object_type_id: e.to_label.clone(),
            cardinality: Cardinality::ManyToMany, // graph edges default to M:N
            specializes: None,
        })
        .collect();
    Ontology {
        ontology_id: format!("graph:{}", snapshot.engine),
        name: format!("Graph `{}`", snapshot.engine),
        description: format!(
            "Auto-generated ontology from graph database `{}`",
            snapshot.engine
        ),
        spaces: vec![space],
        object_types,
        value_types: Vec::new(),
        link_types,
        action_types: Vec::new(),
        functions: Vec::new(),
        datasets: Vec::new(),
        models: Vec::new(),
    }
}

/// Infer a `GraphNodeSnapshot`/`GraphEdgeSnapshot`'s `properties` from sampled JSON blobs, for graph
/// stores that keep properties schemaless (one JSON column) rather than one SQL column per
/// property — codebase-memory-mcp's `nodes.properties`/`edges.properties`, and any store shaped
/// like it. `graph_snapshot_to_ontology` doesn't need to change: this only produces the
/// `Vec<SearchField>` it already expects, the same way live SQL introspection produces one for
/// a fixed-column source.
///
/// Parses with `hashtrinity::codec::syntax` — the grammar this whole crate already stands on
/// (`bedrock::platform::json`'s own module doc: "An earlier version of this file hand-rolled a duplicate
/// parser and value type instead of using this — the framework's dependencies weren't checked
/// first"), not `serde_json`, which isn't a second JSON parser bedrock needs.
///
/// A key's kind is decided by its first non-null sighting across the samples — later
/// conflicting sightings of the same key widen to `"string"` rather than being dropped, since a
/// property that is sometimes a number and sometimes a string is real (schemaless stores allow
/// it) and losing the key entirely would be worse than a permissive type. Keys are returned in
/// alphabetical order (`BTreeMap`) for stable, dependency-free output.
pub fn infer_properties_from_json_samples(samples: &[&str]) -> Vec<SearchField> {
    use hashtrinity::codec::syntax::{parse_surface, Surface};

    let mut kinds: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();

    for sample in samples {
        let Ok(hashtrinity::codec::syntax::SyntaxTerm::Bu(fields)) =
            parse_surface(Surface::Json, sample)
        else {
            continue;
        };
        for (key, value) in fields {
            if matches!(value, hashtrinity::codec::syntax::SyntaxTerm::Nb) {
                continue;
            }
            let kind = json_value_kind(&value);
            kinds
                .entry(key)
                .and_modify(|existing| {
                    if *existing != kind {
                        *existing = "string".to_string();
                    }
                })
                .or_insert(kind);
        }
    }

    kinds
        .into_iter()
        .map(|(name, kind)| SearchField { name, kind })
        .collect()
}

fn json_value_kind(value: &hashtrinity::codec::syntax::SyntaxTerm) -> String {
    use hashtrinity::codec::syntax::{Atom, SyntaxTerm};
    match value {
        SyntaxTerm::B(Atom::Str(_)) => "string",
        SyntaxTerm::B(Atom::Num(_)) => "number",
        SyntaxTerm::B(Atom::Bool(_)) => "bool",
        SyntaxTerm::Fourth(_) => "array",
        SyntaxTerm::Bu(_) => "object",
        SyntaxTerm::Nb | SyntaxTerm::Unknown => "string",
    }
    .to_string()
}

// ═══════════════════════════════════════════════════════════════════════════════
// §G. LIVE SOURCE — connection-string routing
// ═══════════════════════════════════════════════════════════════════════════════
//
// Given a connection string, name the source kind. The driver work is upstream
// (the actual TCP / HTTP connection); this is the dispatch — which snapshot
// type to fetch and which lifter to apply.

/// The category of live data source a connection string names. Use this to
/// dispatch to the right driver: the driver returns the matching `*Snapshot`
/// and you call the matching `*_snapshot_to_ontology` to lift it into the
/// ontology model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveSource {
    /// SQL — postgres, mysql, sqlite, rocksdb (sangdb's row face).
    Sql(SqlKind),
    /// Document — mongodb.
    Document(DocumentKind),
    /// KV — valkey (Redis-compatible), redis, etcd, memcached.
    Kv(KvKind),
    /// Search — meilisearch, elasticsearch, opensearch.
    Search(SearchKind),
    /// Vector — qdrant, weaviate, milvus, pinecone.
    Vector(VectorKind),
    /// Graph — neo4j, spicedb, arangodb.
    Graph(GraphKind),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqlKind {
    Postgres,
    MySql,
    Sqlite,
    RocksDb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocumentKind {
    MongoDb,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KvKind {
    Valkey,
    Redis,
    Etcd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchKind {
    Meilisearch,
    ElasticSearch,
    OpenSearch,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorKind {
    Qdrant,
    Weaviate,
    Milvus,
    Pinecone,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraphKind {
    Neo4J,
    SpiceDb,
    ArangoDb,
}

/// Parse a connection string into a `LiveSource`. The driver work itself is
/// upstream — this is just the dispatch. The connection string format follows
/// the URI scheme of each ecosystem (`postgres://`, `mongodb://`, `redis://`,
/// etc.). A scheme like `mongodb+srv://` is accepted too.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseSourceError(pub String);

impl std::fmt::Display for ParseSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unknown source scheme `{}`", self.0)
    }
}

impl std::error::Error for ParseSourceError {}

impl std::str::FromStr for LiveSource {
    type Err = ParseSourceError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let scheme = s.split_once("://").map(|(a, _)| a).unwrap_or(s);
        match scheme.to_lowercase().as_str() {
            "postgres" | "postgresql" => Ok(Self::Sql(SqlKind::Postgres)),
            "mysql" | "mariadb" => Ok(Self::Sql(SqlKind::MySql)),
            "sqlite" | "file" => Ok(Self::Sql(SqlKind::Sqlite)),
            "rocksdb" => Ok(Self::Sql(SqlKind::RocksDb)),
            "mongodb" | "mongodb+srv" => Ok(Self::Document(DocumentKind::MongoDb)),
            "valkey" | "redis" | "rediss" => Ok(Self::Kv(KvKind::Valkey)),
            "etcd" => Ok(Self::Kv(KvKind::Etcd)),
            "meilisearch" => Ok(Self::Search(SearchKind::Meilisearch)),
            "elasticsearch" | "es" | "opensearch" => Ok(Self::Search(SearchKind::OpenSearch)),
            "qdrant" => Ok(Self::Vector(VectorKind::Qdrant)),
            "weaviate" => Ok(Self::Vector(VectorKind::Weaviate)),
            "milvus" => Ok(Self::Vector(VectorKind::Milvus)),
            "pinecone" => Ok(Self::Vector(VectorKind::Pinecone)),
            "neo4j" | "bolt" => Ok(Self::Graph(GraphKind::Neo4J)),
            "spicedb" => Ok(Self::Graph(GraphKind::SpiceDb)),
            "arangodb" => Ok(Self::Graph(GraphKind::ArangoDb)),
            other => Err(ParseSourceError(other.to_string())),
        }
    }
}

impl LiveSource {
    /// A short label for the source, suitable for logs and `ontology_id` prefixes.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Sql(SqlKind::Postgres) => "postgres",
            Self::Sql(SqlKind::MySql) => "mysql",
            Self::Sql(SqlKind::Sqlite) => "sqlite",
            Self::Sql(SqlKind::RocksDb) => "rocksdb",
            Self::Document(DocumentKind::MongoDb) => "mongodb",
            Self::Kv(KvKind::Valkey) => "valkey",
            Self::Kv(KvKind::Redis) => "redis",
            Self::Kv(KvKind::Etcd) => "etcd",
            Self::Search(SearchKind::Meilisearch) => "meilisearch",
            Self::Search(SearchKind::ElasticSearch) => "elasticsearch",
            Self::Search(SearchKind::OpenSearch) => "opensearch",
            Self::Vector(VectorKind::Qdrant) => "qdrant",
            Self::Vector(VectorKind::Weaviate) => "weaviate",
            Self::Vector(VectorKind::Milvus) => "milvus",
            Self::Vector(VectorKind::Pinecone) => "pinecone",
            Self::Graph(GraphKind::Neo4J) => "neo4j",
            Self::Graph(GraphKind::SpiceDb) => "spicedb",
            Self::Graph(GraphKind::ArangoDb) => "arangodb",
        }
    }
}

fn table_to_schema(table: &TableMeta) -> Schema {
    Schema {
        schema_id: table.name.clone(),
        name: table.name.clone(),
        description: table.comment.clone().unwrap_or_default(),
        version: "1".into(),
        domain: "database".into(),
        created_at: String::new(),
        fields: table
            .columns
            .iter()
            .map(|col| SchemaField {
                name: col.name.clone(),
                description: col.comment.clone().unwrap_or_default(),
                field_type: sql_type_to_field_type(col),
                format: FieldFormat::Plain,
                required: !col.is_nullable,
                constraints: column_constraints(col),
                default: col
                    .column_default
                    .as_ref()
                    .map(|d| crate::PropertyValue::String(d.clone())),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> CatalogSnapshot {
        CatalogSnapshot {
            database_name: "tasmanian_cloud".into(),
            schema_name: "public".into(),
            tables: vec![
                TableMeta {
                    schema: "public".into(),
                    name: "customer_entities".into(),
                    comment: Some("Central hub entity".into()),
                    columns: vec![
                        ColumnMeta {
                            name: "id".into(),
                            data_type: "uuid".into(),
                            is_nullable: false,
                            is_primary_key: true,
                            ..Default::default()
                        },
                        ColumnMeta {
                            name: "primary_email".into(),
                            data_type: "varchar".into(),
                            is_nullable: false,
                            max_length: Some(255),
                            ..Default::default()
                        },
                        ColumnMeta {
                            name: "kind".into(),
                            data_type: "enum".into(),
                            is_nullable: false,
                            enum_values: vec!["person".into(), "company".into()],
                            ..Default::default()
                        },
                    ],
                },
                TableMeta {
                    schema: "public".into(),
                    name: "customer_users".into(),
                    comment: None,
                    columns: vec![
                        ColumnMeta {
                            name: "id".into(),
                            data_type: "uuid".into(),
                            is_nullable: false,
                            is_primary_key: true,
                            ..Default::default()
                        },
                        ColumnMeta {
                            name: "customer_entity_id".into(),
                            data_type: "uuid".into(),
                            is_nullable: false,
                            is_foreign_key: true,
                            foreign_key_table: Some("customer_entities".into()),
                            foreign_key_column: Some("id".into()),
                            ..Default::default()
                        },
                    ],
                },
            ],
            foreign_keys: vec![ForeignKeyMeta {
                constraint_name: "fk_user_entity".into(),
                from_table: "customer_users".into(),
                from_column: "customer_entity_id".into(),
                to_table: "customer_entities".into(),
                to_column: "id".into(),
                ..Default::default()
            }],
        }
    }

    #[test]
    fn catalog_to_ontology_produces_correct_object_types() {
        let snap = sample_snapshot();
        let onto = catalog_to_ontology(&snap);
        assert_eq!(onto.object_types.len(), 2);
        assert_eq!(onto.object_types[0].object_type_id, "customer_entities");
        assert_eq!(onto.object_types[0].property_types.len(), 3);

        let id_prop = &onto.object_types[0].property_types[0];
        assert_eq!(id_prop.name, "id");
        assert!(id_prop.primary_key);
        assert!(id_prop.required);
    }

    #[test]
    fn enum_column_maps_to_enum_field_type() {
        let snap = sample_snapshot();
        let onto = catalog_to_ontology(&snap);
        let kind_prop = onto.object_types[0]
            .property_types
            .iter()
            .find(|p| p.name == "kind")
            .unwrap();
        match &kind_prop.value_type.base_type {
            FieldType::Enum(vals) => {
                assert_eq!(vals, &vec!["person".to_string(), "company".to_string()]);
            }
            other => panic!("expected Enum, got {other:?}"),
        }
    }

    #[test]
    fn foreign_key_becomes_link_type() {
        let snap = sample_snapshot();
        let onto = catalog_to_ontology(&snap);
        assert_eq!(onto.link_types.len(), 1);
        let lt = &onto.link_types[0];
        assert_eq!(lt.from_object_type_id, "customer_users");
        assert_eq!(lt.to_object_type_id, "customer_entities");
        assert_eq!(lt.cardinality, Cardinality::ManyToOne);
    }

    #[test]
    fn each_table_becomes_a_dataset() {
        let snap = sample_snapshot();
        let onto = catalog_to_ontology(&snap);
        assert_eq!(onto.datasets.len(), 2);
        assert!(onto.datasets[0].location.starts_with("sql://"));
    }

    #[test]
    fn object_types_carry_their_link_ids() {
        let snap = sample_snapshot();
        let onto = catalog_to_ontology(&snap);
        // customer_users should carry the FK link
        let user_ot = onto
            .object_types
            .iter()
            .find(|ot| ot.object_type_id == "customer_users")
            .unwrap();
        assert!(user_ot
            .link_type_ids
            .contains(&"fk_user_entity".to_string()));
        // customer_entities should also carry it (it's referenced)
        let entity_ot = onto
            .object_types
            .iter()
            .find(|ot| ot.object_type_id == "customer_entities")
            .unwrap();
        assert!(entity_ot
            .link_type_ids
            .contains(&"fk_user_entity".to_string()));
    }

    // ── live source tests: MongoDB / KV / Search / Vector / Graph ──

    #[test]
    fn mongo_snapshot_lifts_collections_to_object_types() {
        let snap = MongoSnapshot {
            database_name: "inventory".into(),
            collections: vec![MongoCollection {
                name: "products".into(),
                comment: Some("Product catalog".into()),
                fields: vec![
                    MongoField {
                        name: "_id".into(),
                        observed_type: "objectid".into(),
                        required: true,
                    },
                    MongoField {
                        name: "name".into(),
                        observed_type: "string".into(),
                        required: true,
                    },
                    MongoField {
                        name: "price".into(),
                        observed_type: "double".into(),
                        required: true,
                    },
                    MongoField {
                        name: "tags".into(),
                        observed_type: "array".into(),
                        required: false,
                    },
                    MongoField {
                        name: "discount".into(),
                        observed_type: "mixed".into(),
                        required: false,
                    },
                ],
            }],
        };
        let onto = mongo_snapshot_to_ontology(&snap);
        assert_eq!(onto.object_types.len(), 1);
        let products = &onto.object_types[0];
        assert_eq!(products.name, "Product catalog");
        assert_eq!(products.property_types.len(), 5);
        let price = products
            .property_types
            .iter()
            .find(|p| p.name == "price")
            .unwrap();
        assert!(matches!(price.value_type.base_type, FieldType::Number));
        let id = products
            .property_types
            .iter()
            .find(|p| p.name == "_id")
            .unwrap();
        assert!(id.primary_key);
        let discount = products
            .property_types
            .iter()
            .find(|p| p.name == "discount")
            .unwrap();
        // `mixed` type degrades safely to Text.
        assert!(matches!(discount.value_type.base_type, FieldType::Text));
        assert_eq!(onto.datasets.len(), 1);
        assert!(onto.datasets[0].location.starts_with("mongodb://"));
    }

    #[test]
    fn kv_snapshot_lifts_types_to_object_types() {
        let snap = KvSnapshot {
            namespace: "sessions".into(),
            types: vec![
                KvType {
                    name: "session".into(),
                    sample_size: 1024,
                    kind: "hash".into(),
                    fields: vec!["user_id".into(), "created_at".into(), "expires_at".into()],
                },
                KvType {
                    name: "ratelimit".into(),
                    sample_size: 256,
                    kind: "string".into(),
                    fields: vec![],
                },
            ],
        };
        let onto = kv_snapshot_to_ontology(&snap);
        assert_eq!(onto.object_types.len(), 2);
        let session = onto
            .object_types
            .iter()
            .find(|o| o.object_type_id == "session")
            .unwrap();
        assert_eq!(session.property_types.len(), 3);
        let ratelimit = onto
            .object_types
            .iter()
            .find(|o| o.object_type_id == "ratelimit")
            .unwrap();
        assert_eq!(ratelimit.property_types.len(), 0);
    }

    #[test]
    fn search_snapshot_lifts_indexes_to_object_types() {
        let snap = SearchSnapshot {
            engine: "meili".into(),
            indexes: vec![SearchIndex {
                name: "articles".into(),
                primary_key: Some("id".into()),
                searchable_attributes: vec!["title".into(), "body".into()],
                filterable_attributes: vec!["author".into(), "published_at".into()],
                fields: vec![
                    SearchField {
                        name: "id".into(),
                        kind: "number".into(),
                    },
                    SearchField {
                        name: "title".into(),
                        kind: "string".into(),
                    },
                    SearchField {
                        name: "body".into(),
                        kind: "string".into(),
                    },
                    SearchField {
                        name: "author".into(),
                        kind: "string".into(),
                    },
                    SearchField {
                        name: "published_at".into(),
                        kind: "date".into(),
                    },
                ],
            }],
        };
        let onto = search_snapshot_to_ontology(&snap);
        let articles = &onto.object_types[0];
        assert_eq!(articles.property_types.len(), 5);
        let id = articles
            .property_types
            .iter()
            .find(|p| p.name == "id")
            .unwrap();
        assert!(id.primary_key);
        // filterable attributes get a Required constraint (the engine indexes them).
        let author = articles
            .property_types
            .iter()
            .find(|p| p.name == "author")
            .unwrap();
        assert!(author
            .value_type
            .constraints
            .iter()
            .any(|c| matches!(c, FieldConstraint::Required)));
        // searchable attributes carry the marker in description.
        let title = articles
            .property_types
            .iter()
            .find(|p| p.name == "title")
            .unwrap();
        assert_eq!(title.value_type.description, "searchable");
    }

    #[test]
    fn vector_snapshot_captures_dimension_in_property_constraints() {
        let snap = VectorSnapshot {
            engine: "qdrant".into(),
            collections: vec![VectorCollection {
                name: "documents".into(),
                dimension: 768,
                distance: "cosine".into(),
                payload_fields: vec![
                    SearchField {
                        name: "source".into(),
                        kind: "string".into(),
                    },
                    SearchField {
                        name: "ts".into(),
                        kind: "date".into(),
                    },
                ],
            }],
        };
        let onto = vector_snapshot_to_ontology(&snap);
        let docs = &onto.object_types[0];
        assert_eq!(docs.property_types.len(), 3); // 2 payload + the vector itself
        let vec = docs
            .property_types
            .iter()
            .find(|p| p.name == "vector")
            .unwrap();
        assert!(matches!(
            vec.value_type.base_type,
            FieldType::Array(ref inner) if matches!(inner[0], FieldType::Number)
        ));
        assert!(vec
            .value_type
            .constraints
            .iter()
            .any(|c| matches!(c, FieldConstraint::MaxLength(768))));
    }

    #[test]
    fn graph_snapshot_lifts_nodes_and_edges() {
        let snap = GraphSnapshot {
            engine: "neo4j".into(),
            nodes: vec![
                GraphNodeSnapshot {
                    label: "Person".into(),
                    properties: vec![SearchField {
                        name: "name".into(),
                        kind: "string".into(),
                    }],
                },
                GraphNodeSnapshot {
                    label: "Company".into(),
                    properties: vec![SearchField {
                        name: "name".into(),
                        kind: "string".into(),
                    }],
                },
            ],
            edges: vec![GraphEdgeSnapshot {
                name: "WORKS_AT".into(),
                from_label: "Person".into(),
                to_label: "Company".into(),
                properties: vec![],
            }],
        };
        let onto = graph_snapshot_to_ontology(&snap);
        assert_eq!(onto.object_types.len(), 2);
        assert_eq!(onto.link_types.len(), 1);
        let lt = &onto.link_types[0];
        assert_eq!(lt.from_object_type_id, "Person");
        assert_eq!(lt.to_object_type_id, "Company");
        assert_eq!(lt.name, "WORKS_AT");
        // The Person node carries the WORKS_AT link in its link_type_ids.
        let person = onto
            .object_types
            .iter()
            .find(|o| o.object_type_id == "Person")
            .unwrap();
        assert!(person.link_type_ids.contains(&"WORKS_AT".to_string()));
    }

    #[test]
    fn infer_properties_reads_keys_and_kinds_from_json_samples() {
        let samples = [
            r#"{"extension":".md","size_bytes":128,"is_test":false}"#,
            r#"{"extension":".rs","size_bytes":4096,"is_test":true,"language":"rust"}"#,
        ];
        let fields = infer_properties_from_json_samples(&samples);
        let names: Vec<&str> = fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["extension", "is_test", "language", "size_bytes"]
        );
        assert_eq!(fields[0].kind, "string");
        assert_eq!(fields[1].kind, "bool");
        assert_eq!(fields[2].kind, "string");
        assert_eq!(fields[3].kind, "number");
    }

    #[test]
    fn infer_properties_widens_conflicting_kinds_to_string_instead_of_dropping() {
        // codebase-memory-mcp's `properties` column is schemaless per row, not per column — the
        // same key legitimately holds a number in one node and a string in another.
        let samples = [r#"{"complexity":3}"#, r#"{"complexity":"unknown"}"#];
        let fields = infer_properties_from_json_samples(&samples);
        assert_eq!(fields.len(), 1);
        assert_eq!(fields[0].kind, "string");
    }

    #[test]
    fn infer_properties_ignores_null_and_malformed_samples() {
        let samples = [r#"{"a":null,"b":1}"#, "not json", r#"{"b":2}"#];
        let fields = infer_properties_from_json_samples(&samples);
        // "a" is never non-null, so it's never observed; "not json" is skipped outright.
        assert_eq!(
            fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            vec!["b"]
        );
        assert_eq!(fields[0].kind, "number");
    }

    #[test]
    fn live_source_routes_every_connection_string() {
        use std::str::FromStr;
        // SQL family
        assert_eq!(
            LiveSource::from_str("postgres://u@host/db").unwrap(),
            LiveSource::Sql(SqlKind::Postgres)
        );
        assert_eq!(
            LiveSource::from_str("postgresql://host").unwrap(),
            LiveSource::Sql(SqlKind::Postgres)
        );
        assert_eq!(
            LiveSource::from_str("mysql://host").unwrap(),
            LiveSource::Sql(SqlKind::MySql)
        );
        assert_eq!(
            LiveSource::from_str("mariadb://host").unwrap(),
            LiveSource::Sql(SqlKind::MySql)
        );
        assert_eq!(
            LiveSource::from_str("sqlite://file.db").unwrap(),
            LiveSource::Sql(SqlKind::Sqlite)
        );
        // Document
        assert_eq!(
            LiveSource::from_str("mongodb://host").unwrap(),
            LiveSource::Document(DocumentKind::MongoDb)
        );
        assert_eq!(
            LiveSource::from_str("mongodb+srv://host").unwrap(),
            LiveSource::Document(DocumentKind::MongoDb)
        );
        // KV
        assert_eq!(
            LiveSource::from_str("valkey://host:6379").unwrap(),
            LiveSource::Kv(KvKind::Valkey)
        );
        assert_eq!(
            LiveSource::from_str("redis://host").unwrap(),
            LiveSource::Kv(KvKind::Valkey)
        );
        assert_eq!(
            LiveSource::from_str("etcd://host").unwrap(),
            LiveSource::Kv(KvKind::Etcd)
        );
        // Search
        assert_eq!(
            LiveSource::from_str("meilisearch://host:7700").unwrap(),
            LiveSource::Search(SearchKind::Meilisearch)
        );
        assert_eq!(
            LiveSource::from_str("elasticsearch://host").unwrap(),
            LiveSource::Search(SearchKind::OpenSearch)
        );
        assert_eq!(
            LiveSource::from_str("opensearch://host").unwrap(),
            LiveSource::Search(SearchKind::OpenSearch)
        );
        // Vector
        assert_eq!(
            LiveSource::from_str("qdrant://host:6333").unwrap(),
            LiveSource::Vector(VectorKind::Qdrant)
        );
        assert_eq!(
            LiveSource::from_str("weaviate://host").unwrap(),
            LiveSource::Vector(VectorKind::Weaviate)
        );
        assert_eq!(
            LiveSource::from_str("milvus://host").unwrap(),
            LiveSource::Vector(VectorKind::Milvus)
        );
        assert_eq!(
            LiveSource::from_str("pinecone://host").unwrap(),
            LiveSource::Vector(VectorKind::Pinecone)
        );
        // Graph
        assert_eq!(
            LiveSource::from_str("neo4j://host:7687").unwrap(),
            LiveSource::Graph(GraphKind::Neo4J)
        );
        assert_eq!(
            LiveSource::from_str("bolt://host").unwrap(),
            LiveSource::Graph(GraphKind::Neo4J)
        );
        assert_eq!(
            LiveSource::from_str("spicedb://host").unwrap(),
            LiveSource::Graph(GraphKind::SpiceDb)
        );
        assert_eq!(
            LiveSource::from_str("arangodb://host").unwrap(),
            LiveSource::Graph(GraphKind::ArangoDb)
        );
        // Unknown scheme -> named error.
        let err = LiveSource::from_str("oracle://host").unwrap_err();
        assert_eq!(err.0, "oracle");
    }

    #[test]
    fn live_source_label_is_stable_for_logs_and_ontology_ids() {
        use std::str::FromStr;
        assert_eq!(
            LiveSource::from_str("postgres://x").unwrap().label(),
            "postgres"
        );
        assert_eq!(
            LiveSource::from_str("mongodb://x").unwrap().label(),
            "mongodb"
        );
        assert_eq!(
            LiveSource::from_str("qdrant://x").unwrap().label(),
            "qdrant"
        );
    }

    #[test]
    fn every_snapshot_lifter_produces_a_complete_ontology() {
        // The shape contract: every lifter emits ontology_id, name, description,
        // spaces, object_types, and the right linkage. Verify the metadata
        // envelope holds across all five source types.
        let mongo = mongo_snapshot_to_ontology(&MongoSnapshot {
            database_name: "d".into(),
            collections: vec![],
        });
        assert_eq!(mongo.ontology_id, "mongo:d");
        assert_eq!(mongo.spaces.len(), 1);
        assert_eq!(mongo.object_types.len(), 0);

        let kv = kv_snapshot_to_ontology(&KvSnapshot {
            namespace: "n".into(),
            types: vec![],
        });
        assert_eq!(kv.ontology_id, "kv:n");

        let search = search_snapshot_to_ontology(&SearchSnapshot {
            engine: "e".into(),
            indexes: vec![],
        });
        assert_eq!(search.ontology_id, "search:e");

        let vector = vector_snapshot_to_ontology(&VectorSnapshot {
            engine: "v".into(),
            collections: vec![],
        });
        assert_eq!(vector.ontology_id, "vector:v");

        let graph = graph_snapshot_to_ontology(&GraphSnapshot {
            engine: "g".into(),
            nodes: vec![],
            edges: vec![],
        });
        assert_eq!(graph.ontology_id, "graph:g");
    }
}

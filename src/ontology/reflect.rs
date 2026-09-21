//! ontology_reflect — the reflective ontology face.
//!
//! The ontology IS the structs: `sangorm_onto`'s registry holds every registered
//! model's `TableSchema` (name + columns + `parent`/`space` annotations). This
//! module turns that registry into `ObjectType`s and overlays them on top of the
//! static core JSON, so adding a `register(...)` call makes a model appear in the
//! served ontology with zero JSON edits:
//!
//!   1. `reflect_object_types()` — walk the registry, one `ObjectType` per table:
//!      `object_type_id = table name`, properties = columns (data_type → FieldType),
//!      `extends = parent` annotation, `space_id = space` annotation.
//!   2. `overlay_reflected(store, onto)` — after `load_ontology` of the static core,
//!      put each reflected type into the store's row face. Types the JSON already
//!      defines are NOT overwritten (static core wins); new ones are added.
//!   3. `merged_ontology(core)` / `emit_merged(...)` — the update path: static core +
//!      reflected types → a JSON file `lift_ontology` accepts.
//!
//! No new std::collections: the store's rows are a `hashtrinity::Table` and the
//! registry is walked as a `Vec`.

use crate::ontology::{lift_ontology, OntologyStore};
use crate::ontology::{FieldType, ObjectType, Ontology as OntologyModel, PropertyType, ValueType};
use crate::sangorm_onto::{self, ColumnSchema};
use hashtrinity::codec::syntax::{parse_surface, Surface};
use hashtrinity::{FoldExt, Table};

/// Map a registered column's `data_type` string to a `FieldType`.
///
/// The registry's vocabulary is loose ("text", "integer", "real", "string", …);
/// anything unrecognized falls back to `Text` (the richest catch-all for a
/// schema browser — nothing is lost, only untyped).
fn reflect_field_type(data_type: &str) -> FieldType {
    match data_type.to_lowercase().as_str() {
        "text" | "markdown" | "blob" => FieldType::Text,
        "integer" | "int" | "number" | "num" | "real" | "float" | "double" | "decimal" => {
            FieldType::Number
        }
        "string" | "str" | "varchar" | "char" => FieldType::String,
        "boolean" | "bool" => FieldType::Boolean,
        "date" | "datetime" | "timestamp" | "time" => FieldType::Date,
        _ => FieldType::Text,
    }
}

fn column_to_property_type(table: &str, col: &ColumnSchema) -> PropertyType {
    let ft = reflect_field_type(col.data_type);
    PropertyType {
        property_type_id: col.name.to_string(),
        name: col.name.to_string(),
        description: String::new(),
        value_type: ValueType {
            value_type_id: format!("{table}.{}.{}", col.name, ft_name(&ft)),
            name: ft_name(&ft).to_string(),
            description: String::new(),
            base_type: ft,
            constraints: Vec::new(),
        },
        required: !col.is_nullable,
        primary_key: col.is_primary_key,
        shared: false,
    }
}

fn ft_name(ft: &FieldType) -> &'static str {
    match ft {
        FieldType::String => "string",
        FieldType::Number => "number",
        FieldType::Boolean => "boolean",
        FieldType::Date => "date",
        FieldType::Url => "url",
        FieldType::Email => "email",
        FieldType::Phone => "phone",
        FieldType::Text => "text",
        FieldType::Enum(_) => "enum",
        FieldType::Object(_) => "object",
        FieldType::Array(_) => "array",
    }
}

/// Walk the sangorm registry and build one `ObjectType` per registered table.
///
/// `object_type_id = table name`, properties = columns, `extends` = the model's
/// `parent` annotation, `space_id` = its `space` annotation (empty when unset).
/// Links/actions/datasets/models are unknown to structs — the static JSON owns
/// those faces, so they start empty.
pub fn reflect_object_types() -> Vec<ObjectType> {
    crate::sangorm_onto::tables()
        .into_iter()
        .map(|t| {
            let property_types: Vec<PropertyType> = t
                .columns
                .iter()
                .map(|c| column_to_property_type(t.name, c))
                .collect();
            ObjectType {
                object_type_id: t.name.to_string(),
                name: t.name.to_string(),
                description: format!("Reflected from sangorm table `{}`", t.name),
                space_id: t.space.map(str::to_string).unwrap_or_default(),
                extends: t.parent.map(str::to_string),
                property_types,
                link_type_ids: Vec::new(),
                action_type_ids: Vec::new(),
                dataset_ids: Vec::new(),
                model_ids: Vec::new(),
            }
        })
        .collect()
}

/// Overlay the reflected object types onto a store that already holds the static core.
///
/// Uses the store's native row path (`put_row` + `index_name`, exactly what
/// `load_ontology` uses) so reflected types are queryable/searchable identically.
/// A type the static JSON already defines (same `object_type_id`) is NOT
/// overwritten — the core wins; only new types are added. Returns how many
/// reflected types were added.
pub fn overlay_reflected(store: &mut OntologyStore, _onto: &OntologyModel) -> usize {
    let mut added = 0usize;
    for ot in reflect_object_types() {
        let key = ("object_type".to_string(), ot.object_type_id.clone());
        if store.rows.get(&key).is_some() {
            continue; // static core wins
        }
        store.put_row("object_type", &ot.object_type_id, &ot);
        store.index_name(&ot.name, "object_type", &ot.object_type_id);
        added += 1;
    }
    added
}

/// Static core + reflected types as one `Ontology` value. Core types win on id
/// collisions (the JSON's hand-maintained shape is authoritative for the types
/// it knows); reflected types fill the rest. This is the value the emit path
/// serializes — the runtime itself does not need it (the overlay is live).
pub fn merged_ontology(core: &OntologyModel) -> OntologyModel {
    let mut merged = core.clone();
    for ot in reflect_object_types() {
        if merged
            .object_types
            .iter()
            .any(|c| c.object_type_id == ot.object_type_id)
        {
            continue;
        }
        merged.object_types.push(ot);
    }
    merged
}

/// Emit the merged ontology (static core + reflected types) as JSON that
/// `lift_ontology` accepts. The static core file is never modified — the merge
/// is written to `out_path`. Returns how many reflected object types were added.
pub fn emit_merged(
    core_path: &std::path::Path,
    out_path: &std::path::Path,
) -> Result<usize, String> {
    let body = std::fs::read_to_string(core_path)
        .map_err(|e| format!("read {}: {e}", core_path.display()))?;
    let term = parse_surface(Surface::Json, &body)
        .map_err(|e| format!("parse {}: {e:?}", core_path.display()))?;
    let core = lift_ontology(&term).map_err(|e| format!("lift {}: {e}", core_path.display()))?;
    let core_n = core.object_types.len();
    let merged = merged_ontology(&core);
    let added = merged.object_types.len() - core_n;
    let json = serde_json::to_string_pretty(&merged)
        .map_err(|e| format!("serialize merged ontology: {e}"))?;
    std::fs::write(out_path, json).map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok(added)
}

// ── the union ───────────────────────────────────────────────────────────────
//
// The domain ontologies were authored as separate JSON files and never folded into the core, so
// the workspace carried several catalogues that each believed itself complete. Measured
// 2026-08-18 against `UNIVERSAL_ONTOLOGY.json` (185 object types):
//
//     MEDICAL         17 types, 16 absent from the core
//     MANUFACTURING    6 types,  6 absent
//     GRID             7 types,  2 absent
//     MARKET          11 types,  0 absent  (already folded in)
//
// This is the fold that closes that. It is deliberately NOT a new ontology type or a new store:
// `codebase_memory::{zero_collision, into_store}` already state the rule ("one set of types, the
// union has zero collision, the store is one store"), and this reuses the exact load/emit path
// `emit_merged` uses so a unioned file is the same artifact `lift_ontology` already accepts.

/// What a union did, per source — so a merge is auditable rather than a file that got bigger.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnionReport {
    /// `(source, object types added, link types added, datasets added)`.
    pub per_source: Vec<(String, usize, usize, usize)>,
    /// Ids defined by more than one source with **different** definitions. Reported, never
    /// silently resolved: `codebase_memory::namespace_graph` exists precisely because orbit and
    /// codebase-memory-mcp both had a `File` and the ids collided. A merge that picks a winner
    /// quietly is how one of the two domains loses a type nobody notices is gone.
    pub collisions: Vec<String>,
    pub object_types: usize,
    pub link_types: usize,
    pub datasets: usize,
    /// Ids renamed to `{prefix}.{id}` so both the core's and the domain's type survive.
    pub namespaced: usize,
}

fn read_ontology(p: &std::path::Path) -> Result<crate::Ontology, String> {
    let body = std::fs::read_to_string(p).map_err(|e| format!("read {}: {e}", p.display()))?;
    let term =
        parse_surface(Surface::Json, &body).map_err(|e| format!("parse {}: {e:?}", p.display()))?;
    lift_ontology(&term).map_err(|e| format!("lift {}: {e}", p.display()))
}

/// Fold every domain ontology into `core` and write the result to `out_path`.
///
/// Identical definitions dedupe. Same id with a different definition is a **collision**: the core
/// keeps its version and the id is reported, because that is a real modelling decision (a grid
/// `Market` and a financial `Market` are not the same type) and it belongs to a human, not to
/// whichever file happened to load second. The core file is never modified.
pub fn union_ontologies(
    core_path: &std::path::Path,
    domain_paths: &[std::path::PathBuf],
    out_path: &std::path::Path,
    namespace_on_collision: bool,
) -> Result<UnionReport, String> {
    let mut merged = read_ontology(core_path)?;
    let mut report = UnionReport::default();

    for p in domain_paths {
        let mut d = read_ontology(p)?;
        let (mut o, mut l, mut ds) = (0usize, 0usize, 0usize);

        // Resolve collisions by NAMESPACING rather than by dropping. A grid `generator` and a
        // core `generator` are both real; keeping one and discarding the other silently deletes a
        // domain's type. `{prefix}.{id}` follows `codebase_memory::namespace_graph`'s convention
        // exactly — prefix the whole existing id, never rebuild it from parts, because ids like
        // `contains_file` would be truncated by a split-and-reassemble.
        if namespace_on_collision {
            let prefix = if d.ontology_id.is_empty() {
                p.file_stem()
                    .map(|s| s.to_string_lossy().to_lowercase())
                    .unwrap_or_default()
            } else {
                d.ontology_id.clone()
            };
            // old id -> namespaced id. A `Table` (put/get), not a `Vec` scanned with `.find()`:
            // the lookup below runs once per object type AND twice per link type, so a pair-list
            // makes the rename quadratic in the domain's size — and it is the `get` face written
            // longhand, which `scripts/check-faces.py` flags as SCAN.
            let renamed: Table<String, String> = d
                .object_types
                .iter()
                .filter(|ot| {
                    merged
                        .object_types
                        .iter()
                        .any(|c| c.object_type_id == ot.object_type_id && c != *ot)
                })
                .map(|ot| {
                    (
                        ot.object_type_id.clone(),
                        format!("{prefix}.{}", ot.object_type_id),
                    )
                })
                .index_by(|kv| kv);
            let rename = |id: &mut String| {
                if let Some(new) = renamed.get(id) {
                    *id = new.clone();
                }
            };
            for ot in &mut d.object_types {
                rename(&mut ot.object_type_id);
                if let Some(e) = ot.extends.as_mut() {
                    rename(e);
                }
            }
            // A link's endpoints must follow its object types, or the union produces link types
            // pointing at ids that no longer exist — a graph that loads and cannot be walked.
            for lt in &mut d.link_types {
                rename(&mut lt.from_object_type_id);
                rename(&mut lt.to_object_type_id);
                if merged.link_types.iter().any(|c| {
                    c.link_type_id == lt.link_type_id
                        && c.link_type_id != format!("{prefix}.{}", lt.link_type_id)
                }) {
                    lt.link_type_id = format!("{prefix}.{}", lt.link_type_id);
                }
            }
            report.namespaced += renamed.len();
        }

        for ot in d.object_types {
            match merged
                .object_types
                .iter()
                .find(|c| c.object_type_id == ot.object_type_id)
            {
                Some(existing) if *existing != ot => {
                    report.collisions.push(format!(
                        "object_type `{}` differs between core and {}",
                        ot.object_type_id,
                        p.display()
                    ));
                }
                Some(_) => {}
                None => {
                    merged.object_types.push(ot);
                    o += 1;
                }
            }
        }
        for lt in d.link_types {
            match merged
                .link_types
                .iter()
                .find(|c| c.link_type_id == lt.link_type_id)
            {
                Some(existing) if *existing != lt => {
                    report.collisions.push(format!(
                        "link_type `{}` differs between core and {}",
                        lt.link_type_id,
                        p.display()
                    ));
                }
                Some(_) => {}
                None => {
                    merged.link_types.push(lt);
                    l += 1;
                }
            }
        }
        // Datasets and spaces are catalogue entries, not schema: a duplicate id is the same
        // pointer twice, so dedupe is enough and a differing one is not a modelling conflict.
        for d2 in d.datasets {
            if !merged
                .datasets
                .iter()
                .any(|c| c.dataset_id == d2.dataset_id)
            {
                merged.datasets.push(d2);
                ds += 1;
            }
        }
        for sp in d.spaces {
            if !merged.spaces.iter().any(|c| c.space_id == sp.space_id) {
                merged.spaces.push(sp);
            }
        }
        for vt in d.value_types {
            if !merged
                .value_types
                .iter()
                .any(|c| c.value_type_id == vt.value_type_id)
            {
                merged.value_types.push(vt);
            }
        }
        report.per_source.push((p.display().to_string(), o, l, ds));
    }

    report.object_types = merged.object_types.len();
    report.link_types = merged.link_types.len();
    report.datasets = merged.datasets.len();

    let json = serde_json::to_string_pretty(&merged)
        .map_err(|e| format!("serialize unioned ontology: {e}"))?;
    std::fs::write(out_path, json).map_err(|e| format!("write {}: {e}", out_path.display()))?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ObjectType;
    use crate::OntologyStore;

    const CORE_JSON: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/assets/ontologies/UNIVERSAL_ONTOLOGY.json"
    );

    /// The proof test: a dummy model registered into the sangorm registry shows up as a
    /// queryable `object_type` with `extends` resolved — no JSON edit needed. A second
    /// dummy stands in for the real registered models (opsfold registers `grc_findings`
    /// & co. in its own process; bedrock's process registers none of them).
    #[test]
    fn reflect_proof_dummy_model_becomes_object_type_with_extends() {
        crate::sangorm_onto::register(crate::sangorm_onto::TableSchema {
            name: "reflect_proof",
            columns: &[
                ColumnSchema {
                    name: "id",
                    data_type: "integer",
                    is_primary_key: true,
                    is_nullable: false,
                },
                ColumnSchema {
                    name: "name",
                    data_type: "string",
                    is_primary_key: false,
                    is_nullable: false,
                },
                ColumnSchema {
                    name: "notes",
                    data_type: "text",
                    is_primary_key: false,
                    is_nullable: true,
                },
            ],
            parent: Some("asset"),
            space: Some("inventory"),
        });
        crate::sangorm_onto::register(crate::sangorm_onto::TableSchema {
            name: "reflect_proof_2",
            columns: &[ColumnSchema {
                name: "id",
                data_type: "number",
                is_primary_key: true,
                is_nullable: false,
            }],
            parent: Some("event"),
            space: None,
        });
        // A dummy that collides with a core type — the static core must win.
        crate::sangorm_onto::register(crate::sangorm_onto::TableSchema {
            name: "entity",
            columns: &[ColumnSchema {
                name: "id",
                data_type: "number",
                is_primary_key: true,
                is_nullable: false,
            }],
            parent: Some("location"),
            space: None,
        });

        let body = std::fs::read_to_string(CORE_JSON).unwrap();
        let term = parse_surface(Surface::Json, &body).unwrap();
        let core = lift_ontology(&term).expect("static core must lift");
        let mut store = OntologyStore::with_ontology_defaults();
        store.load_ontology(&core);
        let core_n = store
            .rows
            .iter()
            .filter(|((kind, _), _)| kind == "object_type")
            .count();
        assert!(
            core_n >= 39,
            "static core should be non-empty (got {core_n})"
        );

        let added = overlay_reflected(&mut store, &core);
        assert_eq!(
            added, 2,
            "only the two new dummies are added; `entity` collides and is skipped"
        );

        // reflect_proof is queryable as an object_type with extends = asset.
        let proof = store
            .get_row::<ObjectType>("object_type", "reflect_proof")
            .expect("reflected type must be queryable");
        assert_eq!(proof.object_type_id, "reflect_proof");
        assert_eq!(proof.extends.as_deref(), Some("asset"));
        assert_eq!(proof.space_id, "inventory");
        assert_eq!(proof.property_types.len(), 3);
        let id_prop = &proof.property_types[0];
        assert!(id_prop.primary_key && id_prop.required);
        assert_eq!(id_prop.value_type.base_type, FieldType::Number);
        assert_eq!(
            proof.property_types[2].value_type.base_type,
            FieldType::Text
        );
        assert_eq!(
            proof.property_types[1].value_type.base_type,
            FieldType::String
        );

        // The second dummy (the "real model" stand-in) is there too.
        let proof2 = store
            .get_row::<ObjectType>("object_type", "reflect_proof_2")
            .expect("second reflected type must be queryable");
        assert_eq!(proof2.extends.as_deref(), Some("event"));

        // Static core wins: the core's `entity` keeps its own shape (extends = None),
        // the dummy registration did not overwrite it.
        let entity = store
            .get_row::<ObjectType>("object_type", "entity")
            .expect("core `entity` must still be present");
        assert_eq!(
            entity.extends, None,
            "static core wins over a colliding reflected type"
        );
        // The core's OWN four properties, not the dummy's single `id` column. This asserted
        // `is_empty()` until `lift_object_type` was corrected to read the `"properties"` spelling
        // as well as `"property_types"` — `entity` is one of the 113 core types that use the
        // second — at which point it was asserting that the core's real shape had gone missing,
        // the exact opposite of the invariant it is named for.
        assert_eq!(
            entity
                .property_types
                .iter()
                .map(|p| p.property_type_id.as_str())
                .collect::<Vec<_>>(),
            ["id", "name", "description", "space"],
            "static core keeps its own properties; the 1-column dummy did not replace them"
        );

        // The reflected file round-trips through lift_ontology.
        let tmp = std::env::temp_dir().join("reflect_proof_merged.json");
        let added_emit =
            emit_merged(std::path::Path::new(CORE_JSON), &tmp).expect("emit must succeed");
        assert_eq!(added_emit, 2);
        let body = std::fs::read_to_string(&tmp).unwrap();
        let term = parse_surface(Surface::Json, &body).unwrap();
        let re = lift_ontology(&term).expect("emitted file must lift");
        let re_proof = re
            .object_types
            .iter()
            .find(|o| o.object_type_id == "reflect_proof")
            .expect("emitted file must contain the reflected type");
        assert_eq!(re_proof.extends.as_deref(), Some("asset"));
        let re_entity = re
            .object_types
            .iter()
            .find(|o| o.object_type_id == "entity")
            .unwrap();
        assert_eq!(re_entity.extends, None);
        let _ = std::fs::remove_file(&tmp);
    }
}

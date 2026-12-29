//! Generic ontology namespacing, union and instance adapters.
//! Domain quality and benchmark catalogues live in domain-ontologies.

use crate::ontology::{
    canonical_key, canonical_subject_id, twin_edge, Entity,
    GraphEdgeSnapshot, GraphNodeSnapshot, Ontology, OntologyStore, Property,
    PropertyValue, Relationship,
};

// ═══════════════════════════════════════════
// Union correctness — namespacing
// ═══════════════════════════════════════════

/// Prefix every table and FK-reference with `{prefix}.`. Applied after the snapshot is built
/// from bare live names, so SQL queries and the `*_id` FK-naming keep matching real tables.
pub fn namespace_sql(
    prefix: &str,
    mut tables: Vec<crate::TableMeta>,
    mut fks: Vec<crate::ForeignKeyMeta>,
) -> (Vec<crate::TableMeta>, Vec<crate::ForeignKeyMeta>) {
    for t in &mut tables {
        t.name = format!("{prefix}.{}", t.name);
    }
    for fk in &mut fks {
        fk.constraint_name = format!("{prefix}.{}", fk.constraint_name);
        fk.from_table = format!("{prefix}.{}", fk.from_table);
        fk.to_table = format!("{prefix}.{}", fk.to_table);
    }
    (tables, fks)
}

/// Prefix every node label, edge endpoint, and edge id with `{prefix}.`.
///
/// Prefixing the whole existing name rather than rebuilding it from its parts matters: several
/// real edge kinds (`CONTAINS_FILE`, `DEFINES_METHOD`, `TESTS_FILE`) contain underscores, so
/// splitting the old name apart to reassemble it would truncate the kind itself — a real bug
/// caught before the union first ran.
pub fn namespace_graph(
    prefix: &str,
    mut nodes: Vec<GraphNodeSnapshot>,
    edges: Vec<GraphEdgeSnapshot>,
) -> (Vec<GraphNodeSnapshot>, Vec<GraphEdgeSnapshot>) {
    for n in &mut nodes {
        n.label = format!("{prefix}.{}", n.label);
    }
    let edges = edges
        .into_iter()
        .map(|e| GraphEdgeSnapshot {
            name: format!("{prefix}.{}", e.name),
            from_label: format!("{prefix}.{}", e.from_label),
            to_label: format!("{prefix}.{}", e.to_label),
            properties: e.properties,
        })
        .collect();
    (nodes, edges)
}

// ═══════════════════════════════════════════
// Union correctness — collision + one store
// ═══════════════════════════════════════════

/// Assure zero id collisions across the object types and spaces of every ontology in `onto` —
/// checked pairwise across sources, not assumed. This is the check that would have caught
/// orbit's and codebase-memory-mcp's real `File` collision before namespacing existed.
pub fn zero_collision(onto: &[&Ontology]) -> Result<(), String> {
    let mut seen_ot: Vec<&str> = Vec::new();
    let mut seen_space: Vec<&str> = Vec::new();
    for one in onto {
        for ot in &one.object_types {
            if seen_ot.contains(&ot.object_type_id.as_str()) {
                return Err(format!("object_type id collision: {}", ot.object_type_id));
            }
            seen_ot.push(&ot.object_type_id);
        }
        for space in &one.spaces {
            if seen_space.contains(&space.space_id.as_str()) {
                return Err(format!("space id collision: {}", space.space_id));
            }
            seen_space.push(&space.space_id);
        }
    }
    Ok(())
}

/// Load every ontology into one shared store (upsert-by-id) and return the number of distinct
/// object types that landed. `load_ontology` is the whole union mechanism — any further domain
/// joins the same way, through whichever bridge matches its source shape.
pub fn into_store(store: &mut OntologyStore, onto: &[&Ontology]) -> usize {
    let mut landed: Vec<String> = Vec::new();
    for one in onto {
        store.load_ontology(one);
        for ot in &one.object_types {
            if !landed.contains(&ot.object_type_id) {
                landed.push(ot.object_type_id.clone());
            }
        }
    }
    landed.len()
}

/// Materialise the existing Syndesi codegraph row shape into ontology instances.
///
/// Rows are `[path, kind, symbol, line, hash]`, exactly the schema written by
/// `syndesi::space_store::index_tree`. The function deliberately accepts the existing generic
/// rows instead of importing Syndesi or defining a second codegraph model in Bedrock. Syndesi
/// remains responsible for extraction; Bedrock owns canonical identity, instance storage, and
/// shared edge vocabulary.
pub fn load_codegraph_instances(
    store: &mut OntologyStore,
    scope: &str,
    forge: &str,
    repo: &str,
    rows: &[Vec<String>],
) -> Result<usize, String> {
    let repo_key = canonical_key(&format!("{forge}:{repo}"))
        .ok_or_else(|| format!("invalid codegraph repository: {forge}:{repo}"))?;
    let repo_entity = Entity::canonical(
        scope,
        "repository",
        &repo_key,
        "repository",
        format!("codegraph:repository:{forge}:{repo}"),
        vec![
            Property::new("forge", PropertyValue::String(forge.to_string())),
            Property::new("name", PropertyValue::String(repo.to_string())),
        ],
        1.0,
        "",
    )
    .ok_or_else(|| format!("invalid codegraph repository identity: {forge}:{repo}"))?;
    let repo_id = repo_entity.entity_id.clone();
    store.put_row("entity", &repo_id, &repo_entity);
    let mut loaded = 1usize;

    let mut files: Vec<String> = rows.iter().filter_map(|row| row.first().cloned()).collect();
    files.sort();
    files.dedup();
    for path in files {
        let file_key = canonical_key(&format!("{forge}:{repo}:{path}"))
            .ok_or_else(|| format!("invalid codegraph file path: {path}"))?;
        let file_entity = Entity::canonical(
            scope,
            "file",
            &file_key,
            "file",
            format!("codegraph:file:{forge}:{repo}:{path}"),
            vec![Property::new("path", PropertyValue::String(path.clone()))],
            1.0,
            "",
        )
        .ok_or_else(|| format!("invalid codegraph file identity: {path}"))?;
        let file_id = file_entity.entity_id.clone();
        store.put_row("entity", &file_id, &file_entity);
        store.put_relationship(Relationship::new(
            format!("{}:{}:{}", twin_edge::CONTAINS, repo_id, file_id),
            &repo_id,
            &file_id,
            twin_edge::CONTAINS,
            Vec::new(),
        ));
        loaded += 1;

        for (definition_index, row) in rows
            .iter()
            .filter(|row| row.first() == Some(&path))
            .filter(|row| row.len() >= 5 && !row[2].is_empty())
            .enumerate()
        {
            let kind = &row[1];
            let symbol = &row[2];
            let symbol_key = canonical_key(&format!("{forge}:{repo}:{path}:{kind}:{symbol}"))
                .ok_or_else(|| format!("invalid codegraph symbol: {path}:{symbol}"))?;
            let symbol_entity = Entity::canonical(
                scope,
                "symbol",
                &symbol_key,
                "symbol",
                format!("codegraph:symbol:{forge}:{repo}:{path}:{kind}:{symbol}"),
                vec![
                    Property::new("path", PropertyValue::String(path.clone())),
                    Property::new("kind", PropertyValue::Enum(kind.clone())),
                    Property::new("symbol", PropertyValue::String(symbol.clone())),
                    Property::new(
                        "line",
                        row[3]
                            .parse::<f64>()
                            .map(PropertyValue::Number)
                            .unwrap_or(PropertyValue::Null),
                    ),
                    Property::new("hash", PropertyValue::String(row[4].clone())),
                ],
                1.0,
                "",
            )
            .ok_or_else(|| format!("invalid codegraph symbol identity: {path}:{symbol}"))?;
            let symbol_id = symbol_entity.entity_id.clone();
            store.put_row("entity", &symbol_id, &symbol_entity);
            store.put_relationship(Relationship::new(
                format!(
                    "{}:{}:{}:{}",
                    twin_edge::DEFINES,
                    file_id,
                    symbol_id,
                    definition_index
                ),
                &file_id,
                &symbol_id,
                twin_edge::DEFINES,
                Vec::new(),
            ));
            loaded += 1;
        }
    }
    Ok(loaded)
}

/// Materialise a Syndesi room and its runs into the existing planning/runtime graph.
///
/// `runs` carries `(run_id, properties, parent_run_id)`. The property vector is intentionally
/// open: room/run fields can evolve in Syndesi without adding a second Bedrock planning model.
/// The loader owns only subject identity and the stable containment/lineage edges.
pub fn load_room_lineage_instances(
    store: &mut OntologyStore,
    scope: &str,
    room_id: &str,
    room_properties: Vec<Property>,
    parent_room_id: Option<&str>,
    runs: &[(String, Vec<Property>, Option<String>)],
) -> Result<usize, String> {
    let room_key =
        canonical_key(room_id).ok_or_else(|| format!("invalid room identity: {room_id}"))?;
    let room_entity = Entity::canonical(
        scope,
        "room",
        &room_key,
        "room",
        format!("syndesi:room:{room_id}"),
        room_properties,
        1.0,
        "",
    )
    .ok_or_else(|| format!("invalid room identity: {room_id}"))?;
    let room_subject = room_entity.entity_id.clone();
    store.put_row("entity", &room_subject, &room_entity);
    let mut loaded = 1usize;

    if let Some(parent_room_id) = parent_room_id.filter(|id| !id.is_empty()) {
        let parent_key = canonical_key(parent_room_id)
            .ok_or_else(|| format!("invalid parent room identity: {parent_room_id}"))?;
        let parent_subject = canonical_subject_id(scope, "room", &parent_key)
            .ok_or_else(|| format!("invalid parent room identity: {parent_room_id}"))?;
        store.put_relationship(Relationship::new(
            format!("{}:{}:{}", twin_edge::PART_OF, room_subject, parent_subject),
            &room_subject,
            &parent_subject,
            twin_edge::PART_OF,
            Vec::new(),
        ));
    }

    for (run_id, properties, parent_run_id) in runs {
        let run_key =
            canonical_key(run_id).ok_or_else(|| format!("invalid run identity: {run_id}"))?;
        let run_entity = Entity::canonical(
            scope,
            "run",
            &run_key,
            "run",
            format!("syndesi:run:{run_id}"),
            properties.clone(),
            1.0,
            "",
        )
        .ok_or_else(|| format!("invalid run identity: {run_id}"))?;
        let run_subject = run_entity.entity_id.clone();
        store.put_row("entity", &run_subject, &run_entity);
        store.put_relationship(Relationship::new(
            format!("{}:{}:{}", twin_edge::CONTAINS, room_subject, run_subject),
            &room_subject,
            &run_subject,
            twin_edge::CONTAINS,
            Vec::new(),
        ));
        if let Some(parent_run_id) = parent_run_id.as_deref().filter(|id| !id.is_empty()) {
            let parent_key = canonical_key(parent_run_id)
                .ok_or_else(|| format!("invalid parent run identity: {parent_run_id}"))?;
            let parent_subject = canonical_subject_id(scope, "run", &parent_key)
                .ok_or_else(|| format!("invalid parent run identity: {parent_run_id}"))?;
            store.put_relationship(Relationship::new(
                format!("{}:{}:{}", twin_edge::REPLAYS, run_subject, parent_subject),
                &run_subject,
                &parent_subject,
                twin_edge::REPLAYS,
                Vec::new(),
            ));
        }
        loaded += 1;
    }
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ForeignKeyMeta, TableMeta};

    fn table(name: &str) -> TableMeta {
        TableMeta {
            schema: "s".into(),
            name: name.into(),
            comment: None,
            columns: Vec::new(),
        }
    }

    fn graph_node(label: &str) -> GraphNodeSnapshot {
        GraphNodeSnapshot {
            label: label.into(),
            properties: vec![],
        }
    }

    /// The underscore bug: `CONTAINS_FILE` and `CONTAINS_FOLDER` must survive namespacing
    /// as distinct kinds — a naive split-and-reassemble would collapse both to `CONTAINS`.
    #[test]
    fn namespace_graph_keeps_underscored_edge_kinds_distinct() {
        let (nodes, edges) = namespace_graph(
            "cbm",
            vec![graph_node("File"), graph_node("Folder")],
            vec![
                GraphEdgeSnapshot {
                    name: "CONTAINS_FILE".into(),
                    from_label: "Folder".into(),
                    to_label: "File".into(),
                    properties: vec![],
                },
                GraphEdgeSnapshot {
                    name: "CONTAINS_FOLDER".into(),
                    from_label: "Folder".into(),
                    to_label: "Folder".into(),
                    properties: vec![],
                },
            ],
        );
        assert_eq!(nodes[0].label, "cbm.File");
        assert_eq!(edges[0].name, "cbm.CONTAINS_FILE");
        assert_eq!(edges[1].name, "cbm.CONTAINS_FOLDER");
        assert!(edges[0].name != edges[1].name);
        assert_eq!(edges[0].from_label, "cbm.Folder");
        assert_eq!(edges[0].to_label, "cbm.File");
    }

    #[test]
    fn namespace_sql_prefixes_tables_and_fks() {
        let (tables, fks) = namespace_sql(
            "devlake",
            vec![table("repos"), table("commits")],
            vec![ForeignKeyMeta {
                constraint_name: "repos_id_fkey".into(),
                from_table: "commits".into(),
                from_column: "repo_id".into(),
                to_table: "repos".into(),
                to_column: "id".into(),
                on_delete: None,
                on_update: None,
            }],
        );
        assert_eq!(tables[0].name, "devlake.repos");
        assert_eq!(fks[0].constraint_name, "devlake.repos_id_fkey");
        assert_eq!(fks[0].from_table, "devlake.commits");
        assert_eq!(fks[0].to_table, "devlake.repos");
    }

    fn collision_ontology(space: &str, ot: &str) -> Ontology {
        use crate::{ObjectType, Space};
        Ontology {
            ontology_id: format!("graph:{ot}"),
            name: ot.into(),
            description: String::new(),
            spaces: vec![Space {
                space_id: space.into(),
                name: space.into(),
                description: String::new(),
                created_at: String::new(),
            }],
            object_types: vec![ObjectType {
                object_type_id: ot.into(),
                name: ot.into(),
                description: String::new(),
                space_id: space.into(),
                property_types: vec![],
                link_type_ids: vec![],
                action_type_ids: vec![],
                dataset_ids: vec![],
                model_ids: vec![],
                extends: None,
            }],
            value_types: vec![],
            link_types: vec![],
            action_types: vec![],
            functions: vec![],
            datasets: vec![],
            models: vec![],
        }
    }

    #[test]
    fn zero_collision_rejects_un_namespaced_union() {
        let a = collision_ontology("orbit", "File");
        let b = collision_ontology("cbm", "File");
        assert_eq!(
            zero_collision(&[&a, &b]),
            Err("object_type id collision: File".to_string())
        );
    }

    #[test]
    fn zero_collision_passes_once_namespaced() {
        let a = collision_ontology("orbit", "orbit.File");
        let b = collision_ontology("cbm", "cbm.File");
        assert!(zero_collision(&[&a, &b]).is_ok());
    }

    #[test]
    fn into_store_lands_every_object_type_in_one_shared_store() {
        let a = collision_ontology("orbit", "orbit.File");
        let b = collision_ontology("cbm", "cbm.File");
        assert!(zero_collision(&[&a, &b]).is_ok());
        let mut store = OntologyStore::with_ontology_defaults();
        let landed = into_store(&mut store, &[&a, &b]);
        assert_eq!(landed, 2);
        assert!(store
            .get_row::<crate::ObjectType>("object_type", "orbit.File")
            .is_some());
        assert!(store
            .get_row::<crate::ObjectType>("object_type", "cbm.File")
            .is_some());
    }

    #[test]
    fn codegraph_instances_preserve_paths_as_canonical_subjects() {
        let rows = vec![
            vec![
                "src/lib.rs".into(),
                "fn".into(),
                "answer".into(),
                "7".into(),
                "hash-a".into(),
            ],
            vec![
                "src/lib.rs".into(),
                "struct".into(),
                "Answer".into(),
                "12".into(),
                "hash-b".into(),
            ],
        ];
        let mut store = OntologyStore::with_ontology_defaults();
        assert_eq!(
            load_codegraph_instances(&mut store, "fold:core", "github", "fold", &rows),
            Ok(4)
        );

        let file_id = "fold:core/file/github:fold:src%2Flib.rs";
        let file = store
            .get_row::<Entity>("entity", file_id)
            .expect("codegraph file is materialised");
        assert_eq!(
            file.property("path").and_then(PropertyValue::as_string),
            Some("src/lib.rs")
        );
        assert_eq!(store.relationships_from(file_id).len(), 2);
        let repository_id = "fold:core/repository/github:fold";
        assert_eq!(store.relationships_from(repository_id).len(), 1);
    }

    #[test]
    fn room_lineage_keeps_parent_run_context_in_the_shared_graph() {
        let runs = vec![
            (
                "run-1".into(),
                vec![Property::new(
                    "status",
                    PropertyValue::Enum("succeeded".into()),
                )],
                None,
            ),
            (
                "run-2".into(),
                vec![Property::new(
                    "status",
                    PropertyValue::Enum("failed".into()),
                )],
                Some("run-1".into()),
            ),
        ];
        let mut store = OntologyStore::with_ontology_defaults();
        assert_eq!(
            load_room_lineage_instances(
                &mut store,
                "fold:core",
                "room/engineering",
                vec![Property::new(
                    "title",
                    PropertyValue::String("Engineering".into()),
                )],
                Some("room/company"),
                &runs,
            ),
            Ok(3)
        );

        let room_id = "fold:core/room/room%2Fengineering";
        assert_eq!(store.relationships_from(room_id).len(), 3);
        let run_id = "fold:core/run/run-2";
        let run_edges = store.relationships_from(run_id);
        assert_eq!(run_edges.len(), 1);
        assert_eq!(run_edges[0].relationship_type, twin_edge::REPLAYS);
    }

}

//! codebase_memory — the shared development-corpus home (SPEC §6).
//!
//! "The ontology is the shared vocabulary. One set of types. The union has zero collision.
//! The store is one store." This module promotes the union examples (`unified_dev_domain.rs`,
//! `orbit_ontology.rs`, `codebase_memory_ontology.rs`, `devlake_ontology.rs`) from examples
//! into a library: the re-usable pieces that make a many-source union *correct* —
//!
//! * [`namespace_sql`] / [`namespace_graph`] — the fix found the hard way: orbit and
//!   codebase-memory-mcp both had a `File` node, and ids collided across sources until
//!   labels/table-names were namespaced per source. Prefixing the whole existing name
//!   matters: `CONTAINS_FILE` and `CONTAINS_FOLDER` must stay distinct.
//! * [`zero_collision`] / [`into_store`] — the pairwise id-collision check and the
//!   one-store upsert, so a fourth, fifth, sixth domain joins the same way.
//!
//! Plus the two corpus faces the org runs that have no home yet:
//!
//! * `QualitySnapshot` → [`quality_snapshot_to_ontology`] — the SonarQube replacement.
//!   Findings (rule, severity, line, message) and per-file metrics (coverage, duplication,
//!   complexity) land as `issue` / `metric` object types under the same vocabulary. The
//!   security half already has a home (sangsec, `threat`, `forge`).
//! * `BenchSnapshot` → [`bench_snapshot_to_ontology`] — the iota-codespeed surface.
//!   Benchmark runs land as `benchmark` / `bench_run` object types.
//!
//! Both new faces reuse `dbx_ontology::graph_snapshot_to_ontology` — the shared bridge — so
//! they become object/link types in the exact same store as the code graph, no merge code.

use crate::ontology::{
    canonical_key, canonical_subject_id, graph_snapshot_to_ontology, twin_edge, Entity,
    GraphEdgeSnapshot, GraphNodeSnapshot, GraphSnapshot, Ontology, OntologyStore, Property,
    PropertyValue, Relationship, SearchField,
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

// ═══════════════════════════════════════════
// Quality — the SonarQube replacement
// ═══════════════════════════════════════════

/// One quality finding — a rule firing at a location, SonarQube-issue shaped.
#[derive(Clone, Debug)]
pub struct QualityIssue {
    pub file: String,
    pub rule: String,
    /// `info` | `minor` | `major` | `critical` | `blocker`.
    pub severity: String,
    pub message: String,
    pub start_line: Option<u32>,
}

/// One per-file quality metric — coverage, duplication, complexity, maintainability, ...
#[derive(Clone, Debug)]
pub struct QualityMetric {
    pub file: String,
    pub kind: String,
    pub value: f64,
    pub unit: String,
}

/// The quality corpus from one engine. Security has its own home; this is the rest.
#[derive(Clone, Debug, Default)]
pub struct QualitySnapshot {
    pub engine: String,
    pub issues: Vec<QualityIssue>,
    pub metrics: Vec<QualityMetric>,
}

fn field(name: &str, kind: &str) -> SearchField {
    SearchField {
        name: name.to_string(),
        kind: kind.to_string(),
    }
}

/// Lift a quality corpus into the shared `Ontology` via the graph bridge: `file`, `issue`, and
/// `metric` object types with `has_issue` / `has_metric` links. This is the SonarQube-grade
/// surface as one more source in the same store.
pub fn quality_snapshot_to_ontology(snapshot: &QualitySnapshot) -> Ontology {
    let nodes = vec![
        GraphNodeSnapshot {
            label: "file".into(),
            properties: vec![field("path", "string")],
        },
        GraphNodeSnapshot {
            label: "issue".into(),
            properties: vec![
                field("rule", "string"),
                field("severity", "string"),
                field("message", "string"),
                field("line", "number"),
            ],
        },
        GraphNodeSnapshot {
            label: "metric".into(),
            properties: vec![
                field("kind", "string"),
                field("value", "number"),
                field("unit", "string"),
            ],
        },
    ];
    let edges = vec![
        GraphEdgeSnapshot {
            name: "has_issue".into(),
            from_label: "file".into(),
            to_label: "issue".into(),
            properties: vec![],
        },
        GraphEdgeSnapshot {
            name: "has_metric".into(),
            from_label: "file".into(),
            to_label: "metric".into(),
            properties: vec![],
        },
    ];
    graph_snapshot_to_ontology(&GraphSnapshot {
        engine: snapshot.engine.clone(),
        nodes,
        edges,
    })
}

/// Materialise the quality snapshot's observed instances into the shared ontology store.
///
/// [`quality_snapshot_to_ontology`] defines the type catalog; this function is its instance
/// face. It deliberately writes the existing `Entity` and `Relationship` rows rather than
/// introducing a quality-specific twin model. The ordinal is only the source alias for repeated
/// findings; the file path and rule remain properties for inspection and later reconciliation.
pub fn load_quality_instances(
    store: &mut OntologyStore,
    scope: &str,
    snapshot: &QualitySnapshot,
) -> Result<usize, String> {
    let mut loaded = 0usize;
    for (file_index, file) in files_in_quality_snapshot(snapshot).into_iter().enumerate() {
        let file_key = format!("file-{file_index}");
        let file_entity = Entity::canonical(
            scope,
            "file",
            &file_key,
            "file",
            format!("{}:file:{file}", snapshot.engine),
            vec![Property::new("path", PropertyValue::String(file.clone()))],
            1.0,
            "",
        )
        .ok_or_else(|| format!("invalid quality file identity: {file}"))?;
        let file_id = file_entity.entity_id.clone();
        store.put_row("entity", &file_id, &file_entity);
        loaded += 1;

        for (issue_index, issue) in snapshot
            .issues
            .iter()
            .filter(|issue| issue.file == file)
            .enumerate()
        {
            let issue_key = format!("issue-{file_index}-{issue_index}");
            let issue_entity = Entity::canonical(
                scope,
                "issue",
                &issue_key,
                "issue",
                format!("{}:issue:{file_index}:{issue_index}", snapshot.engine),
                vec![
                    Property::new("rule", PropertyValue::String(issue.rule.clone())),
                    Property::new("severity", PropertyValue::Enum(issue.severity.clone())),
                    Property::new("message", PropertyValue::Text(issue.message.clone())),
                    Property::new(
                        "line",
                        issue
                            .start_line
                            .map(|line| PropertyValue::Number(line as f64))
                            .unwrap_or(PropertyValue::Null),
                    ),
                ],
                1.0,
                "",
            )
            .ok_or_else(|| format!("invalid quality issue identity: {}", issue.rule))?;
            let issue_id = issue_entity.entity_id.clone();
            store.put_row("entity", &issue_id, &issue_entity);
            store.put_relationship(Relationship::new(
                format!("{file_id}:{}:{issue_id}", twin_edge::HAS_ISSUE),
                &file_id,
                &issue_id,
                twin_edge::HAS_ISSUE,
                Vec::new(),
            ));
            loaded += 1;
        }

        for (metric_index, metric) in snapshot
            .metrics
            .iter()
            .filter(|metric| metric.file == file)
            .enumerate()
        {
            let metric_key = format!("metric-{file_index}-{metric_index}");
            let metric_entity = Entity::canonical(
                scope,
                "metric",
                &metric_key,
                "metric",
                format!("{}:metric:{file_index}:{metric_index}", snapshot.engine),
                vec![
                    Property::new("kind", PropertyValue::String(metric.kind.clone())),
                    Property::new("value", PropertyValue::Number(metric.value)),
                    Property::new("unit", PropertyValue::String(metric.unit.clone())),
                ],
                1.0,
                "",
            )
            .ok_or_else(|| format!("invalid quality metric identity: {}", metric.kind))?;
            let metric_id = metric_entity.entity_id.clone();
            store.put_row("entity", &metric_id, &metric_entity);
            store.put_relationship(Relationship::new(
                format!("{file_id}:{}:{metric_id}", twin_edge::HAS_METRIC),
                &file_id,
                &metric_id,
                twin_edge::HAS_METRIC,
                Vec::new(),
            ));
            loaded += 1;
        }
    }
    Ok(loaded)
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

fn files_in_quality_snapshot(snapshot: &QualitySnapshot) -> Vec<String> {
    let mut files: Vec<String> = snapshot
        .issues
        .iter()
        .map(|issue| issue.file.clone())
        .chain(snapshot.metrics.iter().map(|metric| metric.file.clone()))
        .collect();
    files.sort();
    files.dedup();
    files
}

// ═══════════════════════════════════════════
// Performance — the iota-codespeed surface
// ═══════════════════════════════════════════

/// One benchmark run — the iota idiom: speed without the quality/bits column is not a result.
#[derive(Clone, Debug)]
pub struct BenchRun {
    pub benchmark: String,
    /// git commit / runs.tsv-style run identity the bench is attributed to.
    pub commit: String,
    pub metric: String,
    pub value: f64,
    pub unit: String,
}

/// The benchmark corpus from one engine (song bench, iota codespeed, ...).
#[derive(Clone, Debug, Default)]
pub struct BenchSnapshot {
    pub engine: String,
    pub runs: Vec<BenchRun>,
}

/// Lift a benchmark corpus into the shared `Ontology`: `benchmark` and `bench_run` object
/// types joined by a `measures` link.
pub fn bench_snapshot_to_ontology(snapshot: &BenchSnapshot) -> Ontology {
    let nodes = vec![
        GraphNodeSnapshot {
            label: "benchmark".into(),
            properties: vec![field("name", "string")],
        },
        GraphNodeSnapshot {
            label: "bench_run".into(),
            properties: vec![
                field("commit", "string"),
                field("metric", "string"),
                field("value", "number"),
                field("unit", "string"),
            ],
        },
    ];
    let edges = vec![GraphEdgeSnapshot {
        name: "measures".into(),
        from_label: "benchmark".into(),
        to_label: "bench_run".into(),
        properties: vec![],
    }];
    graph_snapshot_to_ontology(&GraphSnapshot {
        engine: snapshot.engine.clone(),
        nodes,
        edges,
    })
}

/// Materialise benchmark runs into the same ontology store as their type catalog.
pub fn load_benchmark_instances(
    store: &mut OntologyStore,
    scope: &str,
    snapshot: &BenchSnapshot,
) -> Result<usize, String> {
    let mut loaded = 0usize;
    let mut benchmarks: Vec<String> = snapshot
        .runs
        .iter()
        .map(|run| run.benchmark.clone())
        .collect();
    benchmarks.sort();
    benchmarks.dedup();

    for (benchmark_index, benchmark) in benchmarks.into_iter().enumerate() {
        let benchmark_entity = Entity::canonical(
            scope,
            "benchmark",
            &format!("benchmark-{benchmark_index}"),
            "benchmark",
            format!("{}:benchmark:{benchmark_index}", snapshot.engine),
            vec![Property::new(
                "name",
                PropertyValue::String(benchmark.clone()),
            )],
            1.0,
            "",
        )
        .ok_or_else(|| format!("invalid benchmark identity: {benchmark}"))?;
        let benchmark_id = benchmark_entity.entity_id.clone();
        store.put_row("entity", &benchmark_id, &benchmark_entity);
        loaded += 1;

        for (run_index, run) in snapshot
            .runs
            .iter()
            .filter(|run| run.benchmark == benchmark)
            .enumerate()
        {
            let run_entity = Entity::canonical(
                scope,
                "bench_run",
                &format!("run-{benchmark_index}-{run_index}"),
                "bench_run",
                format!("{}:run:{benchmark_index}:{run_index}", snapshot.engine),
                vec![
                    Property::new("commit", PropertyValue::String(run.commit.clone())),
                    Property::new("metric", PropertyValue::String(run.metric.clone())),
                    Property::new("value", PropertyValue::Number(run.value)),
                    Property::new("unit", PropertyValue::String(run.unit.clone())),
                ],
                1.0,
                "",
            )
            .ok_or_else(|| format!("invalid benchmark run identity: {}", run.commit))?;
            let run_id = run_entity.entity_id.clone();
            store.put_row("entity", &run_id, &run_entity);
            store.put_relationship(Relationship::new(
                format!("{benchmark_id}:{}:{run_id}", twin_edge::MEASURES),
                &benchmark_id,
                &run_id,
                twin_edge::MEASURES,
                Vec::new(),
            ));
            loaded += 1;
        }
    }
    Ok(loaded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_stack::Method;
    use crate::{ColumnMeta, ForeignKeyMeta, TableMeta};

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
    fn quality_ontology_has_issues_and_metrics() {
        let o = quality_snapshot_to_ontology(&QualitySnapshot {
            engine: "native-quality".into(),
            issues: vec![],
            metrics: vec![],
        });
        let types: Vec<String> = o.object_types.iter().map(|t| t.name.clone()).collect();
        assert!(types.contains(&"file".to_string()));
        assert!(types.contains(&"issue".to_string()));
        assert!(types.contains(&"metric".to_string()));
        let links: Vec<String> = o.link_types.iter().map(|l| l.name.clone()).collect();
        assert!(links.contains(&"has_issue".to_string()));
        assert!(links.contains(&"has_metric".to_string()));
        assert_eq!(o.spaces[0].space_id, "native-quality");
    }

    #[test]
    fn quality_instances_use_canonical_entities_and_edges() {
        let snapshot = QualitySnapshot {
            engine: "native-quality".into(),
            issues: vec![QualityIssue {
                file: "src/lib.rs".into(),
                rule: "unsafe_block".into(),
                severity: "major".into(),
                message: "review this block".into(),
                start_line: Some(12),
            }],
            metrics: vec![QualityMetric {
                file: "src/lib.rs".into(),
                kind: "complexity".into(),
                value: 3.0,
                unit: "score".into(),
            }],
        };
        let mut store = OntologyStore::with_ontology_defaults();
        assert_eq!(
            load_quality_instances(&mut store, "fold:core", &snapshot),
            Ok(3)
        );

        let file_id = "fold:core/file/file-0";
        let file = store
            .get_row::<Entity>("entity", file_id)
            .expect("file instance is materialised");
        assert_eq!(
            file.property("path").and_then(PropertyValue::as_string),
            Some("src/lib.rs")
        );
        let edges = store.relationships_from(file_id);
        assert_eq!(edges.len(), 2);
        assert!(edges
            .iter()
            .any(|edge| edge.relationship_type == twin_edge::HAS_ISSUE));
        assert!(edges
            .iter()
            .any(|edge| edge.relationship_type == twin_edge::HAS_METRIC));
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

    #[test]
    fn bench_ontology_has_benchmark_and_run() {
        let o = bench_snapshot_to_ontology(&BenchSnapshot {
            engine: "iota-codespeed".into(),
            runs: vec![],
        });
        let types: Vec<String> = o.object_types.iter().map(|t| t.name.clone()).collect();
        assert!(types.contains(&"benchmark".to_string()));
        assert!(types.contains(&"bench_run".to_string()));
        assert_eq!(o.link_types.len(), 1);
        assert_eq!(o.link_types[0].name, "measures");
    }

    #[test]
    fn benchmark_instances_are_linked_in_the_shared_store() {
        let snapshot = BenchSnapshot {
            engine: "iota-codespeed".into(),
            runs: vec![BenchRun {
                benchmark: "fold_query".into(),
                commit: "abc123".into(),
                metric: "p95_ms".into(),
                value: 4.2,
                unit: "ms".into(),
            }],
        };
        let mut store = OntologyStore::with_ontology_defaults();
        assert_eq!(
            load_benchmark_instances(&mut store, "fold:core", &snapshot),
            Ok(2)
        );
        let benchmark_id = "fold:core/benchmark/benchmark-0";
        let edges = store.relationships_from(benchmark_id);
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].relationship_type, twin_edge::MEASURES);
    }
}

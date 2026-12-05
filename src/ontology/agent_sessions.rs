//! agent_sessions — AI coding sessions as a member of the **fused development ontology**.
//!
//! [`super::codebase_memory`] states the rule this module obeys: *"The ontology is the shared
//! vocabulary. One set of types. The union has zero collision. The store is one store."* It
//! already unions the code graph, orbit/DevLake repo-and-delivery activity, quality snapshots and
//! benchmark runs; [`super::tracker_ontology`] models issues, cycles and projects;
//! [`super::board`] adds boards, states, pages and blocks.
//!
//! The one development domain absent from that union is **what the agents actually did**. Session
//! transcripts sit on disk as JSONL and are mined bottom-up (`modelfold::auto::{agent, episode,
//! action}`), which answers "how many `Read` calls were there" and cannot answer any of the
//! questions the union exists for:
//!
//! - which **episodes** touched the file this **issue** is about?
//! - what did the agent do in the hour before this **commit**?
//! - which **actions** preceded every failed **build**?
//! - which files are hot in sessions but cold in git — read constantly, never changed?
//!
//! Every one of those is a join across domains, and none is expressible while sessions live
//! outside the store. This module supplies the missing vertex.
//!
//! ## It joins the way every other domain joins
//!
//! No new merge path. The domain is described as a [`GraphSnapshot`], lifted by the shared
//! [`graph_snapshot_to_ontology`] bridge, namespaced by [`super::codebase_memory::namespace_graph`]
//! and checked by [`super::codebase_memory::zero_collision`] before
//! [`super::codebase_memory::into_store`]. That is the same five-call sequence the quality and
//! benchmark faces use, and it is the reason a sixth domain costs a snapshot rather than a merge.
//!
//! ## The join vertex is `file`
//!
//! `action --touched--> file` is what makes the union pay. The code graph, the quality corpus and
//! the git/DevLake face all already carry a `file` node, so once an action names one, an episode
//! is one hop from a symbol, two from a quality finding, and two from a commit. Namespacing keeps
//! the *type* ids distinct (`agent.file` vs `orbit.file`) while the **path property** is the value
//! the join runs on — exactly the shape `namespace_graph` was built for after orbit and
//! codebase-memory-mcp collided on `File`.
//!
//! ## Temporal is a first-class edge, not a timestamp column
//!
//! `episode --followed_by--> episode` and `action --preceded--> action` make ordering traversable
//! rather than something a caller re-derives by sorting. `super::provenance` already keeps the
//! episode→fact lineage on the same store, so a derived fact can be walked back to the action that
//! produced it.
//!
//! ## What this module does NOT do
//!
//! It declares the **schema** — object types, link types, properties. Populating instances is the
//! caller's job (`modelfold::auto::episode::episodes_of_session` produces them), and quality of
//! that population is measured there, not asserted here.

// `codebase_memory` is a private module glob-re-exported by `ontology::mod`, so its union
// helpers are reached at the parent path, not through the module name.
use crate::ontology::{
    graph_snapshot_to_ontology, into_store, namespace_graph, zero_collision, GraphEdgeSnapshot,
    GraphNodeSnapshot, GraphSnapshot, Ontology, OntologyStore, SearchField,
};

/// The namespace prefix every type in this domain carries, so `agent.file` never collides with
/// `orbit.file` or the code graph's own.
pub const PREFIX: &str = "agent";

fn field(name: &str, kind: &str) -> SearchField {
    SearchField {
        name: name.to_string(),
        kind: kind.to_string(),
    }
}

fn node(label: &str, props: &[(&str, &str)]) -> GraphNodeSnapshot {
    GraphNodeSnapshot {
        label: label.to_string(),
        properties: props.iter().map(|(n, k)| field(n, k)).collect(),
    }
}

fn edge(name: &str, from: &str, to: &str, props: &[(&str, &str)]) -> GraphEdgeSnapshot {
    GraphEdgeSnapshot {
        name: name.to_string(),
        from_label: from.to_string(),
        to_label: to.to_string(),
        properties: props.iter().map(|(n, k)| field(n, k)).collect(),
    }
}

/// The un-namespaced catalog for the agent-session domain.
///
/// Node types:
/// - `session` — one transcript
/// - `episode` — one human ask and the work that answered it
/// - `action` — one tool call, at its abstracted signature (`modelfold::auto::action::ActionSig`)
/// - `tool` — the capability an action used
/// - `file` — the **join vertex** into the code, quality and git faces
/// - `outcome` — how an episode ended, so failure is queryable rather than derived
#[must_use]
pub fn snapshot() -> GraphSnapshot {
    GraphSnapshot {
        engine: "agent_sessions".to_string(),
        nodes: vec![
            node(
                "session",
                &[
                    ("session_id", "string"),
                    // Which harness wrote it: `opencode`, `antigravity`, `gemini`, `claude`,
                    // `codex`, `pi`. Without it a session from one harness is indistinguishable
                    // from a session from another, and "which harness produced the most
                    // failures" is not answerable.
                    ("harness", "string"),
                    ("project", "string"),
                    ("title", "string"),
                    ("started_at", "date"),
                    ("transcript_path", "string"),
                    ("episodes", "number"),
                    ("turns", "number"),
                ],
            ),
            node(
                "episode",
                &[
                    ("episode_id", "string"),
                    ("index", "number"),
                    ("ask", "string"),
                    ("reply", "string"),
                    // The human's NEXT turn — the correction signal, kept as a field so
                    // "which episodes were immediately pushed back on" is a query.
                    ("next_ask", "string"),
                    ("started_at", "date"),
                    ("n_actions", "number"),
                    ("n_errors", "number"),
                    ("n_repeat_calls", "number"),
                    ("structural_pass", "bool"),
                ],
            ),
            node(
                "action",
                &[
                    ("action_id", "string"),
                    // The abstracted signature, e.g. `Read(file_path:path)` — the level at which
                    // behaviour repeats. The raw arguments are properties, not identity.
                    ("signature", "string"),
                    ("tool", "string"),
                    ("verb", "string"),
                    ("ordinal", "number"),
                    ("is_error", "bool"),
                    ("resolved", "bool"),
                    ("output_bytes", "number"),
                    ("at", "date"),
                ],
            ),
            node("tool", &[("name", "string"), ("kind", "string")]),
            node("file", &[("path", "string")]),
            node("outcome", &[("kind", "string"), ("reason", "string")]),
        ],
        edges: vec![
            edge("contains_episode", "session", "episode", &[]),
            edge("ran_action", "episode", "action", &[("ordinal", "number")]),
            edge("used_tool", "action", "tool", &[]),
            // The join vertex. `mode` distinguishes a read from a write, so "read constantly,
            // never changed" is one query rather than two plus a diff.
            edge(
                "touched",
                "action",
                "file",
                &[("mode", "string"), ("bytes", "number")],
            ),
            edge("ended_with", "episode", "outcome", &[]),
            // Temporal edges — order is traversable, not re-derived by sorting.
            edge(
                "followed_by",
                "episode",
                "episode",
                &[("gap_seconds", "number")],
            ),
            edge("preceded", "action", "action", &[]),
        ],
    }
}

/// The agent-session domain as an [`Ontology`], namespaced under [`PREFIX`].
///
/// Ready to hand to [`super::codebase_memory::into_store`] beside every other domain.
#[must_use]
pub fn agent_sessions_ontology() -> Ontology {
    let snap = snapshot();
    let (nodes, edges) = namespace_graph(PREFIX, snap.nodes, snap.edges);
    graph_snapshot_to_ontology(&GraphSnapshot {
        engine: snap.engine,
        nodes,
        edges,
    })
}

/// Load the agent-session domain into a store **only if** it does not collide with what is
/// already declared, using the union's own pairwise check.
///
/// Returns the number of object types that landed, or the collision that stopped it. Fails
/// closed: a collision returns `Err` and writes nothing, rather than half-merging two domains.
pub fn install(store: &mut OntologyStore, alongside: &[&Ontology]) -> Result<usize, String> {
    let mine = agent_sessions_ontology();
    let mut all: Vec<&Ontology> = alongside.to_vec();
    all.push(&mine);
    zero_collision(&all)?;
    Ok(into_store(store, &[&mine]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ontology::{quality_snapshot_to_ontology, QualitySnapshot};

    #[test]
    fn every_type_is_namespaced_so_file_cannot_collide_with_another_domains_file() {
        let onto = agent_sessions_ontology();
        assert!(
            onto.object_types
                .iter()
                .all(|ot| ot.object_type_id.contains("agent.")),
            "an un-namespaced type is the collision this domain exists to avoid"
        );
        assert!(onto
            .object_types
            .iter()
            .any(|ot| ot.object_type_id.contains("agent.file")));
    }

    #[test]
    fn the_domain_declares_the_six_node_types_and_seven_links() {
        let snap = snapshot();
        assert_eq!(snap.nodes.len(), 6);
        assert_eq!(snap.edges.len(), 7);
        for want in ["session", "episode", "action", "tool", "file", "outcome"] {
            assert!(
                snap.nodes.iter().any(|n| n.label == want),
                "missing node type {want}"
            );
        }
    }

    #[test]
    fn the_join_vertex_and_the_temporal_edges_exist() {
        let snap = snapshot();
        let touched = snap.edges.iter().find(|e| e.name == "touched").unwrap();
        assert_eq!(touched.from_label, "action");
        assert_eq!(touched.to_label, "file", "the join into the code graph");

        let follow = snap.edges.iter().find(|e| e.name == "followed_by").unwrap();
        assert_eq!(follow.from_label, "episode");
        assert_eq!(follow.to_label, "episode", "temporal order is an edge");
    }

    #[test]
    fn it_unions_with_an_existing_domain_without_collision() {
        // The quality face also declares a `file` node. Namespacing is what lets both live.
        let quality = quality_snapshot_to_ontology(&QualitySnapshot {
            engine: "quality".into(),
            issues: Vec::new(),
            metrics: Vec::new(),
        });
        let mine = agent_sessions_ontology();
        assert_eq!(
            zero_collision(&[&quality, &mine]),
            Ok(()),
            "agent sessions must join the union cleanly"
        );
    }

    #[test]
    fn install_lands_the_types_in_a_shared_store() {
        let mut store = OntologyStore::default();
        let quality = quality_snapshot_to_ontology(&QualitySnapshot {
            engine: "quality".into(),
            issues: Vec::new(),
            metrics: Vec::new(),
        });
        let landed = install(&mut store, &[&quality]).expect("no collision");
        assert!(landed >= 6, "six node types at minimum, got {landed}");
    }

    #[test]
    fn installing_twice_is_refused_rather_than_silently_duplicating() {
        let mut store = OntologyStore::default();
        install(&mut store, &[]).expect("first install");
        let mine = agent_sessions_ontology();
        assert!(
            install(&mut store, &[&mine]).is_err(),
            "declaring the same domain twice is a collision, not an upsert"
        );
    }

    #[test]
    fn the_session_carries_the_harness_it_came_from() {
        // Every harness lands in one store, so the session must say which one wrote it —
        // otherwise "which harness produced the most failures" is not answerable.
        let snap = snapshot();
        let session = snap.nodes.iter().find(|n| n.label == "session").unwrap();
        for want in ["harness", "project", "title", "turns"] {
            assert!(
                session.properties.iter().any(|p| p.name == want),
                "session is missing {want}, so a session from one harness is indistinguishable \
                 from a session from another"
            );
        }
    }

    #[test]
    fn the_episode_carries_the_fields_the_high_level_questions_need() {
        let snap = snapshot();
        let ep = snap.nodes.iter().find(|n| n.label == "episode").unwrap();
        for want in ["next_ask", "n_errors", "structural_pass", "started_at"] {
            assert!(
                ep.properties.iter().any(|p| p.name == want),
                "episode is missing {want}, so a whole class of query is unanswerable"
            );
        }
    }
}

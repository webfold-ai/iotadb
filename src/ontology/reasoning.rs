//! Transitive closure over the ontology's link graph — the reasoner `semantica.reasoning`
//! (`ReteEngine`/`DatalogReasoner`/`SPARQLReasoner`) has and this crate did not: [`LinkType`]
//! records that object type A links to object type B, and [`Relationships`] records that entity
//! `a` stands in relation `r` to entity `b`, but neither, on its own, answers "what is reachable
//! from here by following links more than one hop." This module is that walk, at two levels:
//! [`reachable_object_types`] over the schema (what object types **can** reach what, by the
//! catalogue of [`LinkType`]s an [`Ontology`] declares) and [`reachable`] over real data (what an
//! entity **does** reach, by the edges actually stored in a [`Relationships`] graph).
//!
//! ## What this ports, and the honesty caveat on both
//!
//! Two real, unproven-beyond-`rfl` Lean *definitions* stand behind this, and neither should be
//! read as more than that:
//!
//! * `proof/Closures/Applied/OntologyClosure.lean` (`origin/main`, `a314479`, 2026-08-07) defines
//!   `impliedLinks`/`reason`: **one round** of 2-hop closure — for every path `i → j → k` in the
//!   adjacency, fold in the edge `i → k`. Its own docstring calls this "the monotone RDFS/
//!   OWL2-QL/OWL-RL reasoner ... iterated", and is explicit that iterating it is what a real
//!   reasoner needs, not the one-round definition itself. The accompanying theorem
//!   `reason_is_link_fold` is proved by `rfl` alone — `reason` is *defined* as that fold, so the
//!   theorem restates the definition rather than deriving it from, or checking it against, any
//!   published entailment semantics (RDFS, OWL-RL, or otherwise). The file's own warrant section
//!   says this outright: "one 2-hop closure step with no theorem tying it to any published
//!   entailment regime or to a fixpoint." Treat it here as the reference definition this module
//!   generalizes from, never as a proven-correct algorithm.
//! * `proof/Runtime/SangDb.lean` (`origin/sang-data`, unmerged as of this session) defines
//!   `reach`: a Zanzibar/SpiceDB-style walk — expand the frontier of `edge : node → subjects`,
//!   marking each node seen, until the target is found or nothing new is reachable. This is the
//!   SHAPE both functions below actually port: iterate to the fixpoint, not a fixed hop count.
//!   No correctness theorem is attached to `reach` either — same rule applies, same honesty.
//!   Cross-reference: `bedrock::sangdb::reachable` already ports this exact shape over raw `u64`
//!   edge pairs for the SangDB face; this module is the ontology-typed sibling — schema-level
//!   `LinkType` ids and instance-level [`Relationships`] tuples instead of opaque `u64`s.
//!
//! So: the fixpoint-iteration shape is `reach`'s, ported faithfully (frontier + seen-set, run
//! until no new node is found). The *domain* — that this is meaningful over an ontology's link
//! catalogue at all — is `OntologyClosure.lean`'s framing, generalized past its own one-round
//! `impliedLinks` because a real "what's reachable" query needs N hops, not two. Neither
//! citation proves this module computes RDFS/OWL entailment correctly; both are real, honest
//! prior art for the shape, not a proof that the shape is the right one.

use super::{LinkType, Ontology};
use hashtrinity::Table;
use std::collections::VecDeque;

/// Every object-type id reachable from `start` by following the ontology's declared
/// [`LinkType`]s transitively — the schema-level "what CAN reach what" question, paired with
/// [`reachable`]'s instance-level "what DOES reach what, for this entity."
///
/// Ports `SangDb.lean`'s `reach` fixpoint SHAPE (frontier + seen-set, iterate until no new node
/// is found) rather than `OntologyClosure.lean`'s `impliedLinks`/`reason` (a single 2-hop round):
/// real reachability needs N hops, and the module doc above states plainly that neither cited
/// Lean definition carries a correctness theorem beyond restating itself.
///
/// `start` is never in the result — a node does not reach itself by an empty walk. A link whose
/// `to_object_type_id` names an id absent from `ontology.object_types` still contributes an
/// edge: this walks the link catalogue as declared, it does not validate it (that check is
/// `tracker_tests::every_link_and_action_an_object_names_actually_exists`, over the id
/// references the other direction).
pub fn reachable_object_types(ontology: &Ontology, start: &str) -> Vec<String> {
    let mut seen: Table<String, bool> = Table::new();
    seen.mark(start.to_string());
    // LOOP-EXEMPT: BFS FIFO frontier, not a keyed lookup — hashtrinity's four faces don't cover
    // ordered-queue semantics (same precedent as `sangdb/client.rs`'s `check` and
    // `chunkfold`/`webfold`, see fold/AGENTS.md's migration table).
    let mut frontier: VecDeque<String> = VecDeque::from([start.to_string()]);
    let mut out: Vec<String> = Vec::new();
    while let Some(node) = frontier.pop_front() {
        for lt in edges_from(&ontology.link_types, &node) {
            if !seen.has(&lt) {
                seen.mark(lt.clone());
                out.push(lt.clone());
                frontier.push_back(lt);
            }
        }
    }
    out
}

/// Every `to_object_type_id` a [`LinkType`] declares from `node`.
fn edges_from(link_types: &[LinkType], node: &str) -> Vec<String> {
    link_types
        .iter()
        .filter(|lt| lt.from_object_type_id == node)
        .map(|lt| lt.to_object_type_id.clone())
        .collect()
}

// ── link-type specialization: the same walk, one level up the catalogue ────────────────────────

/// Every real `link_type_id` in `ontology` that specializes `id`, directly — one hop, not
/// transitive. Use [`all_link_type_specializations`] for the full closure.
///
/// [`LinkType::specializes`] is the same mechanism [`ObjectType::extends`] already gives object
/// types (`"generator"` extends `"asset"` in `UNIVERSAL_ONTOLOGY.json`) — one field, read here
/// instead of duplicated as a second, parallel taxonomy: `"http_calls"` specializes `"calls"` is
/// data in the ontology itself, not a fact this crate hardcodes about it.
pub fn link_type_specializations(ontology: &Ontology, id: &str) -> Vec<String> {
    ontology
        .link_types
        .iter()
        .filter(|lt| lt.specializes.as_deref() == Some(id))
        .map(|lt| lt.link_type_id.clone())
        .collect()
}

/// The full specialization closure of `id` within `ontology`, transitively, `id` itself included
/// first — "`calls` and every kind of `calls`" as one call instead of walking `specializes` by
/// hand. Same `Table`-backed frontier walk as [`reachable_object_types`]; an `id` with no known
/// children just returns itself.
pub fn all_link_type_specializations(ontology: &Ontology, id: &str) -> Vec<String> {
    let mut seen: Table<String, bool> = Table::new();
    let mut out = Vec::new();
    let mut frontier = vec![id.to_string()];
    while let Some(canonical) = frontier.pop() {
        if seen.has(&canonical) {
            continue;
        }
        seen.mark(canonical.clone());
        out.push(canonical.clone());
        frontier.extend(link_type_specializations(ontology, &canonical));
    }
    out
}

/// The broadest ancestor of `id` within `ontology` — walks [`LinkType::specializes`] to its
/// root. Returns `id` itself if it has no parent (already a root concept, or not a known id at
/// all) — nothing to canonicalize, so there's nothing to hand back but what was asked for.
pub fn canonical_link_type(ontology: &Ontology, id: &str) -> String {
    let mut cur = id.to_string();
    while let Some(lt) = ontology.link_types.iter().find(|lt| lt.link_type_id == cur) {
        match &lt.specializes {
            Some(parent) => cur = parent.clone(),
            None => break,
        }
    }
    cur
}

// ── instance-level: real entities, over the store `provenance` already rides ───────────────────

/// Real-data face of [`reachable_object_types`]: every entity id reachable from `start` by
/// following `relation` edges transitively in a [`Relationships`] graph — "what DOES reach what,
/// for this specific entity", as opposed to the schema's "what CAN reach what."
///
/// [`Relationships::objects_of`] is already the single adjacency step (`subject -> relation ->
/// objects`) `SangDb.lean`'s `reach` takes as its `edge` parameter; this is that function, called
/// repeatedly to the fixpoint instead of the one-hop reads [`super::provenance::sources_of`] and
/// friends already do. One relation name per call, matching how the rest of `provenance` walks
/// one relation at a time (`SOURCE_OF`, `TAGGED`) rather than every edge in the store — an
/// ontology's distinct [`LinkType`]s (`"blocks"`, `"cycle"`, `"assignee"`, ...) are distinct
/// relation names here for the same reason they are distinct link types there.
///
/// `start` is never in the result, and a cycle back to `start` (or anywhere already visited)
/// terminates the walk rather than looping — the `seen` table is exactly what keeps this a
/// fixpoint and not an infinite frontier.
pub fn reachable(rel: &crate::Relationships, relation: &str, start: &str) -> Vec<String> {
    let mut seen: Table<String, bool> = Table::new();
    seen.mark(start.to_string());
    // LOOP-EXEMPT: BFS FIFO frontier, not a keyed lookup — same precedent as
    // `reachable_object_types` above and `sangdb/client.rs`'s `check`.
    let mut frontier: VecDeque<String> = VecDeque::from([start.to_string()]);
    let mut out: Vec<String> = Vec::new();
    while let Some(node) = frontier.pop_front() {
        for next in rel.objects_of(&node, relation) {
            let next = next.to_string();
            if !seen.has(&next) {
                seen.mark(next.clone());
                out.push(next.clone());
                frontier.push_back(next);
            }
        }
    }
    out
}

#[cfg(test)]
mod schema_tests {
    use super::*;
    use crate::tracker_ontology;

    /// The real tracker ontology's link graph, not a toy fixture: `ot.team --issues--> ot.issue`,
    /// then `ot.issue` fans out to `ot.person` (assignee), `ot.issue` itself (parent/blocks,
    /// exercising the cycle/self-loop path through the seen-set), `ot.cycle`, and `ot.label`.
    /// `ot.comment --on--> ot.issue` points the other way, so it must NOT show up.
    #[test]
    fn reachable_object_types_walks_the_real_tracker_link_graph() {
        let ont = tracker_ontology();
        let mut got = reachable_object_types(&ont, "ot.team");
        got.sort();
        assert_eq!(got, vec!["ot.cycle", "ot.issue", "ot.label", "ot.person"]);
    }

    #[test]
    fn a_type_nothing_links_to_is_not_reachable() {
        let ont = tracker_ontology();
        let got = reachable_object_types(&ont, "ot.team");
        assert!(
            !got.contains(&"ot.project".to_string()),
            "nothing in the tracker links a team to a project"
        );
        assert!(
            !got.contains(&"ot.comment".to_string()),
            "comment links INTO issue (`lt.comment_issue`), not out of it"
        );
        assert!(
            !got.contains(&"ot.team".to_string()),
            "the start node is not its own reach"
        );
    }

    /// `ot.person` is named as a link target (`lt.issue_assignee`) but never defined as an
    /// `ObjectType` in the tracker's catalogue — proof this walks the link catalogue itself
    /// rather than the object-type list, exactly as the doc comment states.
    #[test]
    fn a_reachable_id_need_not_be_a_defined_object_type() {
        let ont = tracker_ontology();
        assert!(
            !ont.object_types
                .iter()
                .any(|ot| ot.object_type_id == "ot.person"),
            "fixture assumption: ot.person is link-only in the tracker ontology"
        );
        let got = reachable_object_types(&ont, "ot.team");
        assert!(got.contains(&"ot.person".to_string()));
    }

    fn ontology_with_specializes() -> Ontology {
        let mut ont = tracker_ontology();
        ont.link_types.push(crate::LinkType {
            link_type_id: "lt.http_calls".into(),
            name: "http calls".into(),
            description: String::new(),
            from_object_type_id: "ot.issue".into(),
            to_object_type_id: "ot.issue".into(),
            cardinality: crate::Cardinality::ManyToMany,
            specializes: Some("lt.calls".into()),
        });
        ont.link_types.push(crate::LinkType {
            link_type_id: "lt.calls".into(),
            name: "calls".into(),
            description: String::new(),
            from_object_type_id: "ot.issue".into(),
            to_object_type_id: "ot.issue".into(),
            cardinality: crate::Cardinality::ManyToMany,
            specializes: None,
        });
        ont
    }

    #[test]
    fn link_type_specializations_finds_the_direct_child() {
        let ont = ontology_with_specializes();
        assert_eq!(
            link_type_specializations(&ont, "lt.calls"),
            vec!["lt.http_calls".to_string()]
        );
    }

    #[test]
    fn all_link_type_specializations_includes_the_root_itself() {
        let ont = ontology_with_specializes();
        let mut got = all_link_type_specializations(&ont, "lt.calls");
        got.sort();
        assert_eq!(
            got,
            vec!["lt.calls".to_string(), "lt.http_calls".to_string()]
        );
    }

    #[test]
    fn canonical_link_type_of_a_leaf_is_its_root() {
        let ont = ontology_with_specializes();
        assert_eq!(canonical_link_type(&ont, "lt.http_calls"), "lt.calls");
        assert_eq!(canonical_link_type(&ont, "lt.calls"), "lt.calls");
    }

    #[test]
    fn canonical_link_type_of_an_unknown_id_is_itself() {
        let ont = ontology_with_specializes();
        assert_eq!(canonical_link_type(&ont, "lt.not_real"), "lt.not_real");
    }

    /// The real end-to-end proof: load the actual `UNIVERSAL_ONTOLOGY.json` through the real
    /// import path (`parse_surface` → `lift_ontology`, the same code `OntologyStore::load_schema`
    /// calls), not a hand-built fixture — confirms `"specializes"` written into that file round-
    /// trips through `LinkType` and this module walks it correctly on real, on-disk data.
    #[test]
    fn specializes_round_trips_from_the_real_universal_ontology_json() {
        use hashtrinity::codec::syntax::{parse_surface, Surface};
        let raw = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/assets/ontologies/UNIVERSAL_ONTOLOGY.json"
        ))
        .expect("UNIVERSAL_ONTOLOGY.json must exist");
        let term = parse_surface(Surface::Json, &raw).expect("must parse as JSON");
        let ontology = crate::lift_ontology(&term).expect("must lift into an Ontology");
        let mut calls_children = link_type_specializations(&ontology, "calls");
        calls_children.sort();
        assert_eq!(
            calls_children,
            vec![
                "async_calls",
                "graphql_calls",
                "grpc_calls",
                "http_calls",
                "trpc_calls"
            ]
        );
        assert_eq!(canonical_link_type(&ontology, "http_calls"), "calls");
        assert_eq!(canonical_link_type(&ontology, "override"), "extends");
    }
}

#[cfg(all(test, feature = "native"))]
mod reachability_tests {
    use super::*;
    use crate::Relationships;

    /// A real management chain: alice reports to bob, bob to carol, carol to dana — plus a
    /// sibling branch (erin also reports to carol) that must not leak into alice's reach.
    fn reports_chain() -> Relationships {
        let mut rel = Relationships::new();
        rel.relate("person:alice", "reports_to", "person:bob");
        rel.relate("person:bob", "reports_to", "person:carol");
        rel.relate("person:carol", "reports_to", "person:dana");
        rel.relate("person:erin", "reports_to", "person:carol");
        rel
    }

    #[test]
    fn reachable_follows_the_chain_transitively_not_just_one_hop() {
        let rel = reports_chain();
        let mut got = reachable(&rel, "reports_to", "person:alice");
        got.sort();
        assert_eq!(got, vec!["person:bob", "person:carol", "person:dana"]);
    }

    #[test]
    fn a_sibling_branch_is_not_reachable() {
        // Erin reports to carol too, but that edge points INTO carol, not out of her — alice's
        // forward walk never crosses it. The negative case a bidirectional/undirected walk would
        // get wrong.
        let rel = reports_chain();
        let got = reachable(&rel, "reports_to", "person:alice");
        assert!(!got.contains(&"person:erin".to_string()));
        assert!(
            !got.contains(&"person:alice".to_string()),
            "start is not its own reach"
        );
    }

    /// A cycle back to the start must terminate the walk, not loop forever — the concrete case
    /// the `seen` table exists for.
    #[test]
    fn a_cycle_terminates_and_excludes_the_start_node() {
        let mut rel = Relationships::new();
        rel.relate("loop:a", "next", "loop:b");
        rel.relate("loop:b", "next", "loop:c");
        rel.relate("loop:c", "next", "loop:a");
        let mut got = reachable(&rel, "next", "loop:a");
        got.sort();
        assert_eq!(got, vec!["loop:b", "loop:c"]);
    }

    /// Different relation names are different edge sets — mirrors why an ontology's distinct
    /// `LinkType`s stay distinct relation names at the instance level too.
    #[test]
    fn only_the_named_relation_is_followed() {
        let mut rel = Relationships::new();
        rel.relate("issue:1", "blocks", "issue:2");
        rel.relate("issue:1", "cycle", "cycle:sprint-9");
        let got = reachable(&rel, "blocks", "issue:1");
        assert_eq!(got, vec!["issue:2"]);
    }
}

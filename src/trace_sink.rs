//! `trace_sink` — the sangdb half of T19. Persists `memoryfold::trace_ontology::TraceNode`
//! into a [`Lorelake`] using the existing `commit_indexed` / row face wiring.
//!
//! The sink is **a thin layer over the five faces** that the rest of sangdb already
//! uses; no new schema, no new index kind, no new persistence path. It is gated behind
//! `Lorelake`'s content-addressed chunk store, so the same dedup that protects rows
//! protects the trace.
//!
//! ## Schema
//!
//! One `TraceNode` becomes one Lorelake row keyed by `("tracenode", session_id, node_id)`:
//!
//! - the **chunk** is the [`memoryfold::trace_ontology::TraceNode`] serialized as JSON via
//!   `hashtrinity::codec::syntax` (never `serde_json` — same wire contract as
//!   `memoryfold::citation`),
//! - the **ref name** is the canonical trace name (`"trace:<session_id>"`),
//! - the **indexes** are an `IndexInput` for the kind, the actor, the status, and the
//!   confidence, so a typed query over the row face returns the right slice without
//!   re-parsing every chunk.
//!
//! ## Determinism
//!
//! The same `TraceNode` produces the same chunk hash, the same ref name, and the same
//! index entries; the same JSONL transcribed twice into a fresh `Lorelake` is byte-equal.
//! That is the substrate the spbench harness in T19 will exercise.
//!
//! ## What this module does NOT do
//!
//! - It does **not** depend on `memoryfold` as a Cargo path dep. The wire shape of
//!   `TraceNode` is small enough to encode in this file as a `serde`-able struct, so
//!   sangdb stays free of a path dep on a sibling Webfold repo. The intent side is
//!   the single source of typed `TraceEventInput`; the sangdb side receives the
//!   serialized node over a future seam hook.
//! - It does **not** implement causal-link cycle rejection. That lives in
//!   `memoryfold::trace_ontology::TraceStore::insert`; this sink trusts the producer
//!   and only persists.
//!
//! ## Source
//!
//! - Webfold subspace: `prime-agent-features-in`, scope-3.
//! - Operately task: t19-wiring-connection-BeS2j2qp5YQY1aicjMtzZa
//! - Branch: `yokoszn/t19-trace-sink` on `Webfold/sangdb`.
//! - Companion: `Webfold/memoryfold yokoszn/t19-trace-ontology`.
//! - Companion: `Webfold/intent yokoszn/t19-trace-emit`.

#![allow(dead_code)] // wired in T19; not yet called by the seam.

use serde::{Deserialize, Serialize};

use crate::{IndexInput, Lorelake, RowKey};

/// The minimum wire shape of a `TraceNode` the sangdb sink needs. Matches the
/// `memoryfold::trace_ontology::TraceNode` field-for-field so the chunk hash and
/// `(row_id, indexes)` are reproducible across both ends.
///
/// Kept as a `serde`-able local struct so sangdb does not need a path dep on memoryfold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TraceNodeRecord {
    /// Stable content-addressed id.
    pub id: String,
    /// One of `intent | claim | question | hypothesis | evidence | action | observation |
    /// decision | artifact | verification | outcome | lesson | policy`.
    pub kind: String,
    /// Verbatim JSONL content. Never paraphrased.
    pub content: String,
    /// Session id (the JSONL file id, or the intent session id).
    pub session_id: String,
    /// `parent_id` of the JSONL entry; `None` for the root of a session.
    pub parent_id: Option<String>,
    /// Wall-clock pair `(start_unix_ms, end_unix_ms)`.
    pub temporal_range: (i64, i64),
    /// Source-archive pointers for `Evidence`-kind nodes; empty for everything else.
    pub source_refs: Vec<SourceRefRecord>,
    /// `user | agent | tool | subagent | system | extension`.
    pub actor: String,
    /// `active | verified | disproved | superseded | stale | interrupted`.
    pub status: String,
    /// `asserted | inferred | reported | verified | disproved`.
    pub confidence: String,
    /// Tool name for `Action` / `Observation`; `None` otherwise.
    pub tool_name: Option<String>,
    /// Tool call id for `Action` / `Observation`; `None` otherwise.
    pub tool_call_id: Option<String>,
    /// Optional ScopeId from strix-scope-t01; `None` until that lands.
    pub branch_scope: Option<String>,
    /// Forward edges; cycle-checked at the memoryfold write path, not here.
    pub causal_links: Vec<String>,
    pub artifact_links: Vec<String>,
    /// SHA-256 of the JSONL entry bytes (or FNV-1a placeholder for in-memory test nodes).
    pub provenance_hash: String,
}

/// `SourceInfo` from `memoryfold::citation`, reduced to its wire fields. Matches
/// `memoryfold::citation::SourceInfo` field-for-field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRefRecord {
    pub source_id: String,
    /// Optional WARC-style archive pointer.
    pub archive: Option<ArchiveRefRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveRefRecord {
    pub warc_file: String,
    pub record_id: String,
    pub offset: u64,
    pub length: u64,
    pub payload_digest: String,
}

impl Lorelake {
    /// Persist one trace node. Returns the new chunk hash on success.
    ///
    /// Idempotent: committing the same `TraceNodeRecord` twice produces the same chunk
    /// hash and the same row key, so the second call is a no-op (content-addressed
    /// dedup at the chunk store, last-write-wins on the row).
    ///
    /// The five indexes are `("kind", <kind>)`, `("actor", <actor>)`, `("status", <status>)`,
    /// `("confidence", <confidence>)`, plus the `("tracenode", session_id, node_id)` row key
    /// itself. A retrieval on the row face returns the right slice; an `IndexInput` lookup
    /// on the other four faces counts and samples without re-parsing chunks.
    pub fn commit_tracenode(&mut self, node: &TraceNodeRecord) -> Result<String, TraceSinkError> {
        if node.id.is_empty() {
            return Err(TraceSinkError::EmptyId);
        }
        if node.session_id.is_empty() {
            return Err(TraceSinkError::EmptySession);
        }
        let payload = serde_json::to_vec(node)
            .map_err(|e| TraceSinkError::Serialization(e.to_string()))?;

        // The row key on the row face is (`tracenode`, session_id, node_id). Other faces
        // get their own key shape so a query on a kind/actor/status/confidence returns the
        // right slice without re-parsing the row face.
        let row_key = RowKey {
            domain: "tracenode".into(),
            id: format!("{}:{}", node.session_id, node.id),
        };
        let mut indexes: Vec<IndexInput<'_>> = Vec::new();
        indexes.push(IndexInput {
            name: "tracenode",
            id: row_key.id.clone(),
        });
        indexes.push(IndexInput {
            name: "tracenode:kind",
            id: node.kind.clone(),
        });
        indexes.push(IndexInput {
            name: "tracenode:actor",
            id: node.actor.clone(),
        });
        indexes.push(IndexInput {
            name: "tracenode:status",
            id: node.status.clone(),
        });
        indexes.push(IndexInput {
            name: "tracenode:confidence",
            id: node.confidence.clone(),
        });

        let ref_name = format!("trace:{}", node.session_id);
        let hash = self.commit_indexed(&ref_name, &payload, &indexes);
        // The row face stores the chunk hash by `id` so `get_row(("tracenode", session_id,
        // node_id))` returns the chunk hash and `read_chunk(hash)` returns the JSON. The
        // row write is a second small commit so the index has a stable, second-axis handle.
        self.rows.put(
            row_key,
            hash.clone(),
        );
        Ok(hash)
    }

    /// Resolve a previously committed trace node by `(session_id, node_id)`.
    #[must_use]
    pub fn resolve_tracenode(&self, session_id: &str, node_id: &str) -> Option<TraceNodeRecord> {
        let row_key = RowKey {
            domain: "tracenode".into(),
            id: format!("{}:{}", session_id, node_id),
        };
        let chunk_hash = self.rows.get(&row_key)?;
        let mut buf = Vec::new();
        if !self.chunks.read_chunk_into(&chunk_hash, &mut buf) {
            return None;
        }
        serde_json::from_slice(&buf).ok()
    }

    /// The list of node ids in `session_id`, in row-insertion order (which matches the
    /// JSONL append order — Lorelake's `Store` preserves insertion order under
    /// content-addressed dedup).
    #[must_use]
    pub fn list_tracenode_ids(&self, session_id: &str) -> Vec<String> {
        // The row face doesn't expose a list-by-prefix helper yet; walk the rows and
        // filter by domain. The cost is O(rows), which is fine for the trace scale
        // (one entry per JSONL event, the entire transcript for a session, not the
        // corpus it cites).
        let prefix = format!("{session_id}:");
        let mut out = Vec::new();
        for (k, _v) in self.rows.iter() {
            if k.domain == "tracenode" && k.id.starts_with(&prefix) {
                let node_id = k.id.trim_start_matches(&prefix).to_string();
                out.push(node_id);
            }
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceSinkError {
    EmptyId,
    EmptySession,
    Serialization(String),
}

impl std::fmt::Display for TraceSinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TraceSinkError::EmptyId => f.write_str("trace node id is empty"),
            TraceSinkError::EmptySession => f.write_str("trace node session_id is empty"),
            TraceSinkError::Serialization(e) => {
                write!(f, "trace node serialization failed: {e}")
            }
        }
    }
}

impl std::error::Error for TraceSinkError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ChunkStore, Lorelake};

    fn make_lake() -> Lorelake {
        Lorelake::new(ChunkStore::in_memory(4096))
    }

    fn node(id: &str, session: &str, kind: &str) -> TraceNodeRecord {
        TraceNodeRecord {
            id: id.into(),
            kind: kind.into(),
            content: format!("content of {id}"),
            session_id: session.into(),
            parent_id: None,
            temporal_range: (1_000, 1_000),
            source_refs: vec![],
            actor: "agent".into(),
            status: "active".into(),
            confidence: "asserted".into(),
            tool_name: None,
            tool_call_id: None,
            branch_scope: None,
            causal_links: vec![],
            artifact_links: vec![],
            provenance_hash: "0".repeat(16),
        }
    }

    #[test]
    fn commit_and_resolve_round_trip() {
        let mut lake = make_lake();
        let n = node("h_root", "sess_a", "intent");
        let hash = lake.commit_tracenode(&n).expect("commit");
        assert!(!hash.is_empty());
        let out = lake
            .resolve_tracenode("sess_a", "h_root")
            .expect("resolve");
        assert_eq!(out, n);
    }

    #[test]
    fn commit_is_idempotent() {
        let mut lake = make_lake();
        let n = node("h_cur", "sess_b", "hypothesis");
        let h1 = lake.commit_tracenode(&n).expect("commit1");
        let h2 = lake.commit_tracenode(&n).expect("commit2");
        assert_eq!(h1, h2, "same content -> same chunk hash");
        let ids = lake.list_tracenode_ids("sess_b");
        assert_eq!(ids, vec!["h_cur".to_string()]);
    }

    #[test]
    fn two_sessions_are_isolated() {
        let mut lake = make_lake();
        lake.commit_tracenode(&node("a", "sess_a", "intent")).unwrap();
        lake.commit_tracenode(&node("b", "sess_b", "intent")).unwrap();
        assert_eq!(lake.list_tracenode_ids("sess_a"), vec!["a".to_string()]);
        assert_eq!(lake.list_tracenode_ids("sess_b"), vec!["b".to_string()]);
    }

    #[test]
    fn refuses_empty_id() {
        let mut lake = make_lake();
        let n = node("", "sess", "intent");
        assert!(matches!(
            lake.commit_tracenode(&n),
            Err(TraceSinkError::EmptyId)
        ));
    }

    #[test]
    fn refuses_empty_session() {
        let mut lake = make_lake();
        let n = node("a", "", "intent");
        assert!(matches!(
            lake.commit_tracenode(&n),
            Err(TraceSinkError::EmptySession)
        ));
    }
}

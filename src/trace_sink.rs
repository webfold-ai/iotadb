//! `trace_sink` — the iotadb half of T19. Persists `crate::memory::trace_ontology::TraceNode`
//! into a [`Lorelake`] with [`Lorelake::commit_indexed_onto`], the same one-artifact
//! "data + co-located indexes" commit the rest of the crate uses.
//!
//! No new schema, no new index kind, no new persistence path: a node is a chunked blob, its
//! indexes are [`IndexKind::Lex`] / [`IndexKind::Time`] segments filed in the version's TOC, and
//! it survives a restart exactly the way every other committed artifact does — through
//! [`crate::seal_to_dir`] / [`crate::load_from_dir`].
//!
//! ## Schema
//!
//! One `TraceNode` is **one ref**, `tracenode:<len(session)>:<session>:<node_id>`. The length
//! prefix makes `tracenode:<len>:<session>:` an unambiguous prefix, so a session id containing
//! `:` cannot alias another session's nodes.
//!
//! - the **data** is the node as a hashtrinity `SyntaxTerm`, rendered on the JSON surface
//!   (`codec::syntax::render_surface`, never `serde_json` — the same wire contract as
//!   `crate::memory::citation`);
//! - the **Lex segment** is an `LXS3` segment over four pseudo-documents, one per indexed field
//!   (`kind` = 0, `actor` = 1, `status` = 2, `confidence` = 3), so "which field holds this token"
//!   is the posting list — a typed query reads the segment, not the chunk;
//! - the **Time segment** carries `temporal_range` as its zone map, so a window query prunes on
//!   the TOC ([`Lorelake::time_segments`]) before a byte of index is read.
//!
//! ## Why a ref per node (and not one `trace:<session>` ref)
//!
//! A ref holds exactly one head. One ref per session would make "resolve node X" a walk down the
//! version chain, and `commit_indexed` would chain every commit onto the previous head — so
//! re-committing the *same* node would mint a *different* version hash (parents feed
//! [`Version::content_hash`](crate::Version)). With a ref per node, [`Lorelake::commit_tracenode`]
//! is idempotent (same node → same version hash, no new manifest) and an *updated* node (e.g.
//! `status` active → verified) chains onto its own previous head, so its history is kept.
//!
//! ## What survives a restart
//!
//! `seal_to_dir` carries chunks, manifests, refs and notes. It does **not** carry the ontology
//! `rows` / `edges` / `posting` / `counts` / `log` faces, and `load_from_dir` returns them empty.
//! This sink therefore never keeps state in `rows`: everything resolves through
//! ref → manifest → chunks, which is the part that is sealed. Two consequences: lookups
//! are O(refs) scans (fine at trace scale — one entry per JSONL event), and `list`/`query`
//! return ids in ref-name order, not insertion order.
//!
//! ## What this module does NOT do
//!
//! - It does **not** depend on `memoryfold`: [`TraceNodeRecord`] is the wire shape, field for
//!   field, so iotadb stays free of a path dep on a sibling repository.
//! - It does **not** reject causal-link cycles; that lives in
//!   `crate::memory::trace_ontology::TraceStore::insert`. This sink trusts the producer.
//! - It does **not** index pre-1970 timestamps: the zone map is [`crate::PartitionStats`]
//!   (`u64`), so a negative `temporal_range` is refused with [`TraceSinkError::NegativeTime`]
//!   rather than wrapped.
//!
//! ## Source
//!
//! - Webfold subspace: `prime-agent-features-in`, scope-3.
//! - Operately tasks: t19-wiring-connection-BeS2j2qp5YQY1aicjMtzZa (module),
//!   g13-iotadb-trace-sink-not-GJKl3WppAWOfDkxyVxzOFj (port to the current `IndexInput` /
//!   `RowKey` shapes and ungate).
//! - Companion: the trace-ontology work in the memory layer.
//! - Companion: the trace-emit work in the intent tooling.

use wirefold::codec::syntax::{parse_surface, render_surface, Surface};
use wirefold::Term;

use crate::lex_bm25::{lex_bm25_tokenize, Bm25Index, LexBm25Segment};
use crate::{IndexInput, IndexKind, LexSegment, Lorelake};

/// The minimum wire shape of a `TraceNode` the iotadb sink needs. Matches the
/// `crate::memory::trace_ontology::TraceNode` field-for-field (as documented there; not compared
/// against memoryfold's source in this crate), so a record renders the same bytes every time.
#[derive(Clone, Debug, PartialEq, Eq, Term)]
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

/// `SourceInfo` from `crate::memory::citation`, reduced to its wire fields. Matches
/// `crate::memory::citation::SourceInfo` field-for-field.
#[derive(Clone, Debug, PartialEq, Eq, Term)]
pub struct SourceRefRecord {
    pub source_id: String,
    /// Optional WARC-style archive pointer.
    pub archive: Option<ArchiveRefRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Term)]
pub struct ArchiveRefRecord {
    pub warc_file: String,
    pub record_id: String,
    pub offset: u64,
    pub length: u64,
    pub payload_digest: String,
}

/// The four indexed fields. The discriminant is the pseudo-document id the field's tokens are
/// posted under in the node's `Lex` segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TraceField {
    Kind = 0,
    Actor = 1,
    Status = 2,
    Confidence = 3,
}

impl TraceNodeRecord {
    /// The node as bytes: its `SyntaxTerm` on the JSON surface. Deterministic — the same record
    /// always renders the same bytes, which is what makes the chunk hash reproducible.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        render_surface(&self.to_term(), Surface::Json).into_bytes()
    }

    /// Inverse of [`to_bytes`](Self::to_bytes).
    ///
    /// # Errors
    /// [`TraceSinkError::Decode`] if the bytes are not UTF-8, not JSON, or not a `TraceNode`.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, TraceSinkError> {
        let text = std::str::from_utf8(bytes).map_err(|e| TraceSinkError::Decode(e.to_string()))?;
        let term = parse_surface(Surface::Json, text).map_err(|e| TraceSinkError::Decode(e.msg))?;
        Self::from_term(&term).map_err(|e| TraceSinkError::Decode(e.msg))
    }

    /// The `Lex` segment bytes for the four indexed fields, one pseudo-document per field.
    #[must_use]
    pub fn lex_segment_bytes(&self) -> Vec<u8> {
        lex_segment_of([&self.kind, &self.actor, &self.status, &self.confidence])
    }

    /// The `Time` segment bytes: `start` then `end`, little-endian `u64`. The zone map carries
    /// the same pair, so the prune never has to read these.
    ///
    /// # Errors
    /// [`TraceSinkError::NegativeTime`] if either end is before the epoch.
    pub fn time_segment(&self) -> Result<(Vec<u8>, [u64; 2]), TraceSinkError> {
        let (start, end) = self.temporal_range;
        let to_u64 = |t: i64| u64::try_from(t).map_err(|_| TraceSinkError::NegativeTime(t));
        let stamps = [to_u64(start)?, to_u64(end)?];
        let mut bytes = Vec::with_capacity(16);
        bytes.extend_from_slice(&stamps[0].to_le_bytes());
        bytes.extend_from_slice(&stamps[1].to_le_bytes());
        Ok((bytes, stamps))
    }
}

/// A `Lex` segment over `[kind, actor, status, confidence]` texts, field index = document id.
#[must_use]
pub fn lex_segment_of(fields: [&str; 4]) -> Vec<u8> {
    let docs = fields.iter().enumerate().map(|(i, text)| (i as u64, *text));
    Bm25Index::build(docs).segment_bytes()
}

/// The ref a node lives under. `<len>:` makes the per-session prefix unambiguous.
#[must_use]
pub fn tracenode_ref(session_id: &str, node_id: &str) -> String {
    format!("{}{node_id}", tracenode_prefix(session_id))
}

fn tracenode_prefix(session_id: &str) -> String {
    format!("tracenode:{}:{session_id}:", session_id.len())
}

/// A local, optimistic write of one trace node plus its lexical/time columns.
/// This token is scoped to the ref derived by the existing trace identity rule.
/// It does not confer permissions, represent a SQL session, or publish a ref.
pub struct TraceTransaction {
    root: crate::root_transaction::RootTransaction,
    ref_name: String,
}

pub struct PreparedTrace {
    tx: TraceTransaction,
    payload: Vec<u8>,
    lex_bytes: Vec<u8>,
    time_bytes: Vec<u8>,
    stamps: [u64; 2],
}

#[derive(Debug, PartialEq, Eq)]
pub enum TraceTransactionError {
    InvalidRecord(TraceSinkError),
    IdentityMismatch,
    Root(crate::root_transaction::RootCommitError),
}

impl TraceTransaction {
    pub fn expected_root(&self) -> Option<&str> {
        self.root.expected_root()
    }

    /// Build only this node's working bytes and co-located indexes. No store writes.
    pub fn stage(self, node: &TraceNodeRecord) -> Result<PreparedTrace, TraceTransactionError> {
        if node.id.is_empty() {
            return Err(TraceTransactionError::InvalidRecord(
                TraceSinkError::EmptyId,
            ));
        }
        if node.session_id.is_empty() {
            return Err(TraceTransactionError::InvalidRecord(
                TraceSinkError::EmptySession,
            ));
        }
        if tracenode_ref(&node.session_id, &node.id) != self.ref_name {
            return Err(TraceTransactionError::IdentityMismatch);
        }
        let (time_bytes, stamps) = node
            .time_segment()
            .map_err(TraceTransactionError::InvalidRecord)?;
        Ok(PreparedTrace {
            tx: self,
            payload: node.to_bytes(),
            lex_bytes: node.lex_segment_bytes(),
            time_bytes,
            stamps,
        })
    }

    pub fn rollback(self) {
        self.root.rollback();
    }
}

impl PreparedTrace {
    /// A stale token conflicts even when its staged payload equals the live node.
    /// A fresh exact replay reuses the existing root only when both index bytes
    /// and index metadata agree. Legacy index formats may thus be rewritten by
    /// this opt-in API; the existing commit_tracenode behavior is unchanged.
    pub fn commit(self, lake: &mut Lorelake) -> Result<String, TraceTransactionError> {
        use crate::root_transaction::RootCommitError;
        let actual = lake.resolve_ref(&self.tx.ref_name);
        let expected = self.tx.root.expected_root();
        if actual.as_deref() != expected {
            return Err(TraceTransactionError::Root(RootCommitError::Conflict {
                expected: expected.map(str::to_owned),
                actual,
            }));
        }
        let lex = LexBm25Segment::input(&self.lex_bytes).expect("newly built segment opens");
        let indexes = [lex, IndexInput::time(&self.time_bytes, &self.stamps)];
        if let Some(head) = expected {
            let exact = lake.checkout(head).as_deref() == Some(self.payload.as_slice())
                && lake.get_version(head).is_some_and(|version| {
                    version.toc.len() == indexes.len()
                        && version.toc.iter().zip(&indexes).enumerate().all(
                            |(i, (segment, input))| {
                                segment.kind == input.kind
                                    && segment.len == input.bytes.len()
                                    && segment.zone == input.zone
                                    && lake.read_segment_bytes(head, i).as_deref()
                                        == Some(input.bytes)
                            },
                        )
                });
            if exact {
                return Ok(head.to_owned());
            }
        }
        self.tx
            .root
            .stage_replace(&self.payload, &indexes)
            .commit(lake)
            .map(|receipt| receipt.version)
            .map_err(TraceTransactionError::Root)
    }

    pub fn rollback(self) {
        self.tx.rollback();
    }
}

impl Lorelake {
    /// Capture one trace-node root for later validated local publication.
    pub fn begin_tracenode_transaction(
        &self,
        session_id: &str,
        node_id: &str,
    ) -> Result<TraceTransaction, TraceTransactionError> {
        if session_id.is_empty() {
            return Err(TraceTransactionError::InvalidRecord(
                TraceSinkError::EmptySession,
            ));
        }
        if node_id.is_empty() {
            return Err(TraceTransactionError::InvalidRecord(
                TraceSinkError::EmptyId,
            ));
        }
        let ref_name = tracenode_ref(session_id, node_id);
        Ok(TraceTransaction {
            root: self.begin_root_transaction(&ref_name),
            ref_name,
        })
    }

    /// Persist one trace node. Returns the version hash of the node's artifact.
    ///
    /// Idempotent: committing a byte-identical node again returns the existing head and writes
    /// nothing. Committing a *changed* node under the same `(session_id, id)` chains onto the
    /// previous head, so the older state stays reachable through [`Lorelake::log`].
    ///
    /// # Errors
    /// [`TraceSinkError::EmptyId`], [`TraceSinkError::EmptySession`], or
    /// [`TraceSinkError::NegativeTime`]; nothing is written in any of those cases.
    pub fn commit_tracenode(&mut self, node: &TraceNodeRecord) -> Result<String, TraceSinkError> {
        if node.id.is_empty() {
            return Err(TraceSinkError::EmptyId);
        }
        if node.session_id.is_empty() {
            return Err(TraceSinkError::EmptySession);
        }
        let (time_bytes, stamps) = node.time_segment()?;
        let payload = node.to_bytes();
        let ref_name = tracenode_ref(&node.session_id, &node.id);

        // The segments are pure functions of fields that are inside `payload`, so equal payload
        // implies equal segments and the whole artifact is unchanged.
        if let Some(head) = self.resolve_ref(&ref_name) {
            if self.checkout(&head).as_deref() == Some(payload.as_slice()) {
                return Ok(head);
            }
        }

        let lex_bytes = node.lex_segment_bytes();
        let lex = LexBm25Segment::input(&lex_bytes).expect("a segment we just wrote opens");
        let indexes = [lex, IndexInput::time(&time_bytes, &stamps)];
        Ok(self.commit_indexed(&ref_name, &payload, &indexes))
    }

    /// Resolve a previously committed trace node by `(session_id, node_id)`.
    #[must_use]
    pub fn resolve_tracenode(&self, session_id: &str, node_id: &str) -> Option<TraceNodeRecord> {
        let head = self.resolve_ref(&tracenode_ref(session_id, node_id))?;
        TraceNodeRecord::from_bytes(&self.checkout(&head)?).ok()
    }

    /// The node ids in `session_id`, sorted. Reads refs, which is what a restart preserves.
    #[must_use]
    pub fn list_tracenode_ids(&self, session_id: &str) -> Vec<String> {
        let prefix = tracenode_prefix(session_id);
        let mut ids: Vec<String> = self
            .list_refs()
            .into_iter()
            .filter_map(|r| r.strip_prefix(&prefix).map(str::to_string))
            .collect();
        ids.sort();
        ids
    }

    /// Node ids in `session_id` whose `field` text contains every token of `value`
    /// (case-folded), answered from each node's `Lex` segment without decoding its chunk.
    /// A node whose segment is missing or unreadable does not match.
    #[must_use]
    pub fn tracenode_ids_where(
        &self,
        session_id: &str,
        field: TraceField,
        value: &str,
    ) -> Vec<String> {
        let tokens = lex_bm25_tokenize(value);
        if tokens.is_empty() {
            return Vec::new();
        }
        let want = field as u64;
        self.tracenode_ids_filtered(session_id, |lake, version| {
            let Some(seg) = version
                .segments(IndexKind::Lex)
                .first()
                .map(|(_, s)| (*s).clone())
            else {
                return false;
            };
            let mut buf = Vec::new();
            if !lake.read_chunk_into(&seg.hash, &mut buf) {
                return false;
            }
            // New nodes carry an `LXS3` segment; nodes committed before the consolidation carry the
            // legacy `LXS2` one, which stays readable (no `LXS2` writer remains).
            if let Some(lex) = LexBm25Segment::open(&buf) {
                return tokens.iter().all(|t| lex.member_ids(t).contains(&want));
            }
            let Some(lex) = LexSegment::open(&buf) else {
                return false;
            };
            tokens.iter().all(|t| lex.search(t).contains(&want))
        })
    }

    /// Node ids in `session_id` whose `temporal_range` overlaps `[from, to]`, decided from the
    /// TOC zone maps alone ([`Lorelake::time_segments`]) — no index byte is read.
    #[must_use]
    pub fn tracenode_ids_in_window(&self, session_id: &str, from: u64, to: u64) -> Vec<String> {
        let prefix = tracenode_prefix(session_id);
        let mut ids: Vec<String> = self
            .list_refs()
            .into_iter()
            .filter_map(|r| {
                let id = r.strip_prefix(&prefix)?.to_string();
                let head = self.resolve_ref(&r)?;
                (!self.time_segments(&head, from, to).is_empty()).then_some(id)
            })
            .collect();
        ids.sort();
        ids
    }

    fn tracenode_ids_filtered(
        &self,
        session_id: &str,
        keep: impl Fn(&Lorelake, &crate::Version) -> bool,
    ) -> Vec<String> {
        let prefix = tracenode_prefix(session_id);
        let mut ids: Vec<String> = self
            .list_refs()
            .into_iter()
            .filter_map(|r| {
                let id = r.strip_prefix(&prefix)?.to_string();
                let head = self.resolve_ref(&r)?;
                let version = self.manifests.get(&head)?;
                keep(self, version).then_some(id)
            })
            .collect();
        ids.sort();
        ids
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceSinkError {
    EmptyId,
    EmptySession,
    /// `temporal_range` has an end before the epoch; the zone map is `u64`.
    NegativeTime(i64),
    /// The stored bytes are not a `TraceNode` term.
    Decode(String),
}

impl std::fmt::Display for TraceSinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TraceSinkError::EmptyId => f.write_str("trace node id is empty"),
            TraceSinkError::EmptySession => f.write_str("trace node session_id is empty"),
            TraceSinkError::NegativeTime(t) => {
                write!(
                    f,
                    "trace node temporal_range has a pre-epoch end ({t}); the time zone map is u64"
                )
            }
            TraceSinkError::Decode(e) => write!(f, "trace node decode failed: {e}"),
        }
    }
}

impl std::error::Error for TraceSinkError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_lake() -> Lorelake {
        Lorelake::new(64, 256, 1024)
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
        assert_eq!(lake.resolve_tracenode("sess_a", "h_root"), Some(n));
        assert_eq!(lake.resolve_tracenode("sess_a", "absent"), None);
    }

    /// Every field type the record has, including the awkward ones: `Option`s both ways, nested
    /// `Vec<struct>`, an `Option<struct>`, the `(i64, i64)` tuple, and text that JSON must escape.
    #[test]
    fn full_record_with_awkward_text_round_trips_through_bytes() {
        let mut n = node("h_full", "sess_f", "evidence");
        n.content =
            "quote \" backslash \\ newline \n tab \t unicode \u{00e9}\u{4e2d} 12345 true null"
                .into();
        n.parent_id = Some("h_root".into());
        n.temporal_range = (7, 9_000_000_000_000);
        n.tool_name = Some("Bash".into());
        n.tool_call_id = Some("call_1".into());
        n.branch_scope = Some("scope:strix/t01".into());
        n.causal_links = vec!["a".into(), "b".into()];
        n.artifact_links = vec![];
        n.source_refs = vec![
            SourceRefRecord {
                source_id: "s1".into(),
                archive: None,
            },
            SourceRefRecord {
                source_id: "s2".into(),
                archive: Some(ArchiveRefRecord {
                    warc_file: "x.warc.gz".into(),
                    record_id: "r".into(),
                    offset: u64::from(u32::MAX) + 1,
                    length: 42,
                    payload_digest: "sha256:ab".into(),
                }),
            },
        ];
        assert_eq!(TraceNodeRecord::from_bytes(&n.to_bytes()), Ok(n.clone()));
        let mut lake = make_lake();
        lake.commit_tracenode(&n).unwrap();
        assert_eq!(lake.resolve_tracenode("sess_f", "h_full"), Some(n));
    }

    #[test]
    fn commit_is_idempotent_and_deterministic() {
        let mut lake = make_lake();
        let n = node("h_cur", "sess_b", "hypothesis");
        let h1 = lake.commit_tracenode(&n).expect("commit1");
        let manifests = lake.manifests.len();
        let h2 = lake.commit_tracenode(&n).expect("commit2");
        assert_eq!(h1, h2, "same node -> same version hash");
        assert_eq!(
            lake.manifests.len(),
            manifests,
            "the repeat wrote no manifest"
        );
        assert_eq!(lake.list_tracenode_ids("sess_b"), vec!["h_cur".to_string()]);

        let mut other = make_lake();
        assert_eq!(
            other.commit_tracenode(&n).unwrap(),
            h1,
            "a fresh lake derives the same hash"
        );
    }

    #[test]
    fn a_changed_node_chains_onto_its_previous_head() {
        let mut lake = make_lake();
        let n = node("h_x", "sess_c", "claim");
        let v1 = lake.commit_tracenode(&n).unwrap();
        let mut verified = n.clone();
        verified.status = "verified".into();
        let v2 = lake.commit_tracenode(&verified).unwrap();
        assert_ne!(v1, v2);
        assert!(
            lake.is_ancestor(&v1, &v2),
            "the old state stays in the chain"
        );
        assert_eq!(lake.resolve_tracenode("sess_c", "h_x"), Some(verified));
        assert_eq!(
            lake.tracenode_ids_where("sess_c", TraceField::Status, "verified"),
            vec!["h_x".to_string()]
        );
        assert!(lake
            .tracenode_ids_where("sess_c", TraceField::Status, "active")
            .is_empty());
    }

    #[test]
    fn two_sessions_are_isolated() {
        let mut lake = make_lake();
        lake.commit_tracenode(&node("a", "sess_a", "intent"))
            .unwrap();
        lake.commit_tracenode(&node("b", "sess_b", "intent"))
            .unwrap();
        assert_eq!(lake.list_tracenode_ids("sess_a"), vec!["a".to_string()]);
        assert_eq!(lake.list_tracenode_ids("sess_b"), vec!["b".to_string()]);
    }

    /// `s` + `a:b:c` vs `s:1:x` + ... would alias under a naive `session:id` join.
    #[test]
    fn a_colon_in_a_session_id_cannot_alias_another_session() {
        let mut lake = make_lake();
        lake.commit_tracenode(&node("c", "a:b", "intent")).unwrap();
        lake.commit_tracenode(&node("b:c", "a", "intent")).unwrap();
        assert_eq!(lake.list_tracenode_ids("a:b"), vec!["c".to_string()]);
        assert_eq!(lake.list_tracenode_ids("a"), vec!["b:c".to_string()]);
    }

    #[test]
    fn typed_queries_answer_from_the_index() {
        let mut lake = make_lake();
        let mut a = node("a", "s", "intent");
        a.temporal_range = (100, 200);
        let mut b = node("b", "s", "action");
        b.actor = "tool".into();
        b.temporal_range = (300, 400);
        let mut c = node("c", "s", "action");
        c.status = "verified".into();
        c.temporal_range = (150, 350);
        for n in [&a, &b, &c] {
            lake.commit_tracenode(n).unwrap();
        }
        let ids = |v: Vec<String>| v;
        assert_eq!(
            ids(lake.tracenode_ids_where("s", TraceField::Kind, "action")),
            vec!["b", "c"]
        );
        assert_eq!(
            ids(lake.tracenode_ids_where("s", TraceField::Actor, "tool")),
            vec!["b"]
        );
        assert_eq!(
            ids(lake.tracenode_ids_where("s", TraceField::Status, "verified")),
            vec!["c"]
        );
        // A token held by one field must not match through another: "action" is a kind, not an actor.
        assert!(lake
            .tracenode_ids_where("s", TraceField::Actor, "action")
            .is_empty());
        assert_eq!(
            ids(lake.tracenode_ids_in_window("s", 0, 99)),
            Vec::<String>::new()
        );
        assert_eq!(ids(lake.tracenode_ids_in_window("s", 250, 260)), vec!["c"]);
        assert_eq!(
            ids(lake.tracenode_ids_in_window("s", 190, 310)),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn refuses_empty_id() {
        let mut lake = make_lake();
        let n = node("", "sess", "intent");
        assert_eq!(lake.commit_tracenode(&n), Err(TraceSinkError::EmptyId));
    }

    #[test]
    fn refuses_empty_session() {
        let mut lake = make_lake();
        let n = node("a", "", "intent");
        assert_eq!(lake.commit_tracenode(&n), Err(TraceSinkError::EmptySession));
    }

    #[test]
    fn refuses_a_pre_epoch_time_instead_of_wrapping_it() {
        let mut lake = make_lake();
        let mut n = node("a", "sess", "intent");
        n.temporal_range = (-5, 10);
        assert_eq!(
            lake.commit_tracenode(&n),
            Err(TraceSinkError::NegativeTime(-5))
        );
        assert!(lake.list_refs().is_empty(), "a refused node writes nothing");
    }

    #[test]
    fn garbage_bytes_are_a_decode_error_not_a_panic() {
        assert!(matches!(
            TraceNodeRecord::from_bytes(b"\xff\xfe"),
            Err(TraceSinkError::Decode(_))
        ));
        assert!(matches!(
            TraceNodeRecord::from_bytes(b"{\"id\":1}"),
            Err(TraceSinkError::Decode(_))
        ));
    }
}

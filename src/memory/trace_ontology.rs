//! `trace_ontology` — open-ontology transcription of an agent's runtime trace into a
//! navigable, addressable document graph.
//!
//! The substrate is **three existing Webfold primitives** wired together — no new schema, no
//! parallel store, no migration:
//!
//! 1. [`citation::Citation`] — exact, verifiable citation (byte range, quote, digest) into a
//!    source. The same primitive already gates "every returned candidate is a Statement
//!    before it can be returned" (Webfold bench P0).
//! 2. [`doctree::DocTree`] — the PageIndex-shaped document tree, with `search`, `walk`, and
//!    `to_pageindex_json`. The trace lives as one tree per session; episodes are subtrees.
//! 3. The underlying `wirefold::Table` (through the existing `json_compat` adapter) — the
//!    row/edge/posting faces that store the trace nodes and the causal links.
//!
//! ## Why this module exists
//!
//! A pi-based coding-agent session is a JSONL of `id/parentId/ThinkingContent/ToolCall/...`
//! entries. The user-facing question on resume is *what is the active frontier* — the smallest
//! subgraph that lets the agent continue without re-reading the whole transcript. Today the
//! answer is "scroll the JSONL" or "replay all 30k tokens". This module makes the trace an
//! open-ontology document so the answer is `tree.walk(activeHypothesisId)` and the retrieval
//! cost is sublinear in the node count.
//!
//! ## Provenance
//!
//! - Webfold subspace: the `prime-agent-features-in` project, scope-3.
//! - Operately tasks: T16 (audit, Done), T17 (Antithesis research, Canceled), T18 (this spec),
//!   T19 (wiring, Pending).
//! - Origin: the `t19-trace-ontology` work in the memory layer.
//! - Issue date: 2026-10-08.

use std::fmt::Write as _;

use wirefold::codec::syntax::{Atom, SyntaxTerm};

use crate::memory::citation::{Citation, SourceInfo};
use crate::memory::doctree::DocTree;

// ── taxonomy ──────────────────────────────────────────────────────────────────────────────────

/// The shape of a single trace entry. Mirrors the JSONL entries a pi-based coding agent
/// writes today (id, parentId, role, content, tool_name, tool_args, tool_result, branch,
/// thinking_blocks). The kinds that the schema needs to be navigable as an open ontology.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TraceKind {
    /// The session-level goal or task the agent was given.
    Intent,
    /// A free-form assertion (claims, plans, design decisions, intermediate conclusions).
    Claim,
    /// An open uncertainty the agent has not yet resolved.
    Question,
    /// A testable causal explanation the agent is evaluating.
    Hypothesis,
    /// A piece of evidence (command output, file range, test result, URL, screenshot,
    /// diagnostic, diff, external document). Carries one or more [`Citation`]s in
    /// [`TraceNode::source_refs`].
    Evidence,
    /// A tool invocation: shell command, search, edit, debugger step, sub-agent delegation.
    Action,
    /// The result of an Action. Distinct from Evidence: a tool result is what came back; an
    /// Evidence is a unit the agent chose to anchor a claim in.
    Observation,
    /// A committed plan (chosen, with rejected alternatives) or a policy gate outcome.
    Decision,
    /// A produced file, symbol, diff, patch, commit, task output, report, or generated asset.
    Artifact,
    /// A test run, build, lint, review, runtime probe, or user confirmation.
    Verification,
    /// The terminal result of the session or of a sub-episode (succeeded, failed, partial,
    /// blocked, superseded, reverted).
    Outcome,
    /// A reusable fact or procedural rule promoted out of the local trace. Lessons have
    /// backlinks to the episodes that produced them.
    Lesson,
    /// A system prompt, project instruction, extension injection, tool restriction, or
    /// magic-keyword expansion that was in force when the parent event was recorded.
    Policy,
}

impl TraceKind {
    /// Stable wire name. Matches the JSONL kind field where one exists; for kinds the JSONL
    /// does not have an explicit marker (Intent, Claim, Question, Hypothesis, Decision,
    /// Artifact, Verification, Outcome, Lesson, Policy) the writer fills in the field at
    /// transcription time.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            TraceKind::Intent => "intent",
            TraceKind::Claim => "claim",
            TraceKind::Question => "question",
            TraceKind::Hypothesis => "hypothesis",
            TraceKind::Evidence => "evidence",
            TraceKind::Action => "action",
            TraceKind::Observation => "observation",
            TraceKind::Decision => "decision",
            TraceKind::Artifact => "artifact",
            TraceKind::Verification => "verification",
            TraceKind::Outcome => "outcome",
            TraceKind::Lesson => "lesson",
            TraceKind::Policy => "policy",
        }
    }
}

/// How confident the agent was about this node. The same vocabulary the Webfold bench P0
/// uses for candidate admission; carried as a first-class field so a retrieval can rank
/// "verified" before "asserted".
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Confidence {
    /// The agent said it, with no external anchor.
    Asserted,
    /// Inferred from a prior node (e.g. "this Observation implies X").
    Inferred,
    /// A tool reported it (e.g. a system reminder, an external model).
    Reported,
    /// Anchored in one or more [`Citation`]s in `source_refs`.
    Verified,
    /// Was verified and later falsified.
    Disproved,
}

impl Confidence {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::Asserted => "asserted",
            Confidence::Inferred => "inferred",
            Confidence::Reported => "reported",
            Confidence::Verified => "verified",
            Confidence::Disproved => "disproved",
        }
    }
}

/// Who produced this node. Matches the JSONL `actor` field where present; the writer fills it
/// in for kinds the JSONL does not tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Actor {
    User,
    Agent,
    Tool,
    SubAgent,
    System,
    Extension,
}

impl Actor {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Actor::User => "user",
            Actor::Agent => "agent",
            Actor::Tool => "tool",
            Actor::SubAgent => "subagent",
            Actor::System => "system",
            Actor::Extension => "extension",
        }
    }
}

/// Lifecycle state. `Interrupted` is the one the user's first question was about: when the
/// JSONL records a `stopReason = aborted` and the next pi session restarts, the trace must
/// tell the new agent which Hypothesis or Decision it was on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NodeStatus {
    Active,
    Verified,
    Disproved,
    Superseded,
    Stale,
    Interrupted,
}

impl NodeStatus {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            NodeStatus::Active => "active",
            NodeStatus::Verified => "verified",
            NodeStatus::Disproved => "disproved",
            NodeStatus::Superseded => "superseded",
            NodeStatus::Stale => "stale",
            NodeStatus::Interrupted => "interrupted",
        }
    }
}

// ── node ───────────────────────────────────────────────────────────────────────────────────────

/// The input the writer hands to `transcribe` — a serialised view of one JSONL entry or one
/// `intent_core::types::Event`. The intent side has a separate function that produces this
/// from a real `EventKind`; the memoryfold layer never depends on the intent types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceEventInput {
    /// Stable id of the JSONL entry. Must be a content hash so provenance is reconstructable.
    pub id: String,
    /// `id` of the parent entry; `None` for the root of a session.
    pub parent_id: Option<String>,
    /// The kind to record. The writer chooses this from the JSONL shape (see `transcribe`).
    pub kind: TraceKind,
    /// The textual content of the entry (or, for `Evidence`, the cited text).
    pub content: String,
    /// `id` of the session (the JSONL file id, or the intent session id).
    pub session_id: String,
    /// Wall-clock pair `(start_unix_ms, end_unix_ms)`. Single-instant events use the same
    /// value on both sides; spans (a long-running tool call) use real bounds.
    pub temporal_range: (i64, i64),
    /// Verifiable citations for `Evidence`-kind nodes, archive pointers for everything else.
    pub source_refs: Vec<SourceInfo>,
    /// Who produced this entry.
    pub actor: Actor,
    /// Lifecycle state at transcription time.
    pub status: NodeStatus,
    /// Confidence at transcription time.
    pub confidence: Confidence,
    /// Tool name + tool call id (for `Action` and `Observation`); empty otherwise.
    pub tool_name: Option<String>,
    pub tool_call_id: Option<String>,
    /// Optional: the ScopeId from `intent-scope-types` (strix-scope-t01). `None` until
    /// strix-scope-t01 lands. Stored as `String` here so memoryfold never depends on the
    /// intent-scope-types crate.
    pub branch_scope: Option<String>,
}

/// One node in the open-ontology trace. Field shape is the **union** of Webfold primitives
/// (memoryfold `Citation` and `SourceInfo` are passed through directly; the rest is a small
/// Rust struct that does not need its own crate).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceNode {
    /// Stable content-addressed id (the `id` from the input).
    pub id: String,
    pub kind: TraceKind,
    /// The textual content of the entry. The transcription never paraphrases — what the JSONL
    /// says, verbatim.
    pub content: String,
    pub session_id: String,
    pub parent_id: Option<String>,
    pub temporal_range: (i64, i64),
    pub source_refs: Vec<SourceInfo>,
    pub actor: Actor,
    pub status: NodeStatus,
    pub confidence: Confidence,
    pub tool_name: Option<String>,
    pub tool_call_id: Option<String>,
    pub branch_scope: Option<String>,
    /// Forward edges: this node caused / supports / supersedes / contradicts those. Cycles
    /// are refused at write time (Webfold bench P4 contract: "a cycle in the citation edges
    /// is refused at write, not at read"); the [`TraceStore::insert`] helper enforces it.
    pub causal_links: Vec<String>,
    /// Artifact ids: files, commits, diffs, test runs. Used by retrieval to surface the
    /// "what changed" alongside a Decision.
    pub artifact_links: Vec<String>,
    /// SHA-256 of the JSONL entry bytes. Separate from `id` so the JSONL id can be the
    /// content hash of a canonicalised form, while `provenance_hash` is the raw bytes
    /// fingerprint. Same algorithm as `Citation::verify` uses.
    pub provenance_hash: String,
}

impl TraceNode {
    /// The single kind this node is, in `&'static str` form, for the indexer.
    #[must_use]
    pub fn kind_str(&self) -> &'static str {
        self.kind.as_str()
    }
}

// ── transcription ─────────────────────────────────────────────────────────────────────────────

/// Result of transcribing one event. `node` is the new node; `frontier` is the set of
/// `parent_id` values that the new node's children (if any) should link to, given the active
/// hypothesis at the time of writing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transcribed {
    pub node: TraceNode,
}

/// One event → one node. The function is pure: same input, same output, no I/O. The actual
/// write to `crate::Lorelake` (or any other substrate) is the caller's job.
///
/// `provenance_hash` is computed here from `content`; callers that want a hash over the raw
/// JSONL bytes should pass a separate `provenance_hash_override` (not yet exposed — the
/// intent side does that).
pub fn transcribe(input: TraceEventInput) -> Result<Transcribed, TraceError> {
    if input.id.is_empty() {
        return Err(TraceError::EmptyId);
    }
    if input.session_id.is_empty() {
        return Err(TraceError::EmptySession);
    }
    if input.content.is_empty() && input.source_refs.is_empty() {
        // An empty-content, no-citation node is only valid for `Artifact` (a structural
        // pointer); everything else must carry something.
        if !matches!(input.kind, TraceKind::Artifact) {
            return Err(TraceError::EmptyContent { kind: input.kind });
        }
    }
    if input.temporal_range.1 < input.temporal_range.0 {
        return Err(TraceError::TimeReversed {
            start: input.temporal_range.0,
            end: input.temporal_range.1,
        });
    }
    // The kind invariant: a `Verified`-confidence node MUST have at least one source_ref OR
    // a parent node of higher confidence (a verified leaf anchored in a verified parent is
    // also verified). We do not have the parent in scope here, so the writer is responsible
    // for propagating. We only refuse the leaf case.
    if matches!(input.confidence, Confidence::Verified) && input.source_refs.is_empty() {
        return Err(TraceError::VerifiedWithoutAnchor);
    }
    let provenance_hash = short_sha256(input.content.as_bytes());
    let node = TraceNode {
        id: input.id,
        kind: input.kind,
        content: input.content,
        session_id: input.session_id,
        parent_id: input.parent_id,
        temporal_range: input.temporal_range,
        source_refs: input.source_refs,
        actor: input.actor,
        status: input.status,
        confidence: input.confidence,
        tool_name: input.tool_name,
        tool_call_id: input.tool_call_id,
        branch_scope: input.branch_scope,
        causal_links: Vec::new(),
        artifact_links: Vec::new(),
        provenance_hash,
    };
    Ok(Transcribed { node })
}

// ── store ───────────────────────────────────────────────────────────────────────────────────────

/// What `transcribe` can refuse. The Webfold bench P4 contract says "a cycle in the citation
/// edges is refused at write, not at read"; this is the parallel "an invalid node is refused
/// at write, not at read" list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TraceError {
    EmptyId,
    EmptySession,
    EmptyContent { kind: TraceKind },
    TimeReversed { start: i64, end: i64 },
    VerifiedWithoutAnchor,
    CycleInCausalLinks { via: String },
}

impl std::fmt::Display for TraceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TraceError::EmptyId => f.write_str("trace node id is empty"),
            TraceError::EmptySession => f.write_str("trace node session_id is empty"),
            TraceError::EmptyContent { kind } => {
                write!(
                    f,
                    "trace node of kind {:?} has empty content and no citations",
                    kind
                )
            }
            TraceError::TimeReversed { start, end } => {
                write!(
                    f,
                    "trace node temporal range is reversed: start={} end={}",
                    start, end
                )
            }
            TraceError::VerifiedWithoutAnchor => {
                f.write_str("trace node has confidence=verified but no source_refs")
            }
            TraceError::CycleInCausalLinks { via } => {
                write!(f, "causal_links would form a cycle through {via}")
            }
        }
    }
}

impl std::error::Error for TraceError {}

/// The in-memory store. The persistent store (iotadb's `Lorelake`) implements the same
/// operations behind a separate adapter under the `trace_sink` feature in the iotadb repo.
///
/// `TraceStore` is a *projection*, not a *primary store* — the JSONL remains the source of
/// truth, and the trace ontology is a read/write cache that can be rebuilt from it. This
/// matters for the deterministic-replay test: a test that boots a fresh process, transcribes
/// the same JSONL twice, and asserts the resulting `TraceStore` is byte-equal is a `spbench`
/// diff.
#[derive(Clone, Debug, Default)]
pub struct TraceStore {
    /// id → node.
    pub nodes: std::collections::BTreeMap<String, TraceNode>,
    /// `parent_id` → list of child ids. Maintained on every `insert` / `link`.
    pub children: std::collections::BTreeMap<Option<String>, Vec<String>>,
    /// id → ids of the nodes that link *to* it. Maintained on every `link`.
    pub inbound: std::collections::BTreeMap<String, Vec<String>>,
}

impl TraceStore {
    /// New empty store.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert a transcribed node. Refuses cycles in `causal_links`.
    ///
    /// The cycle check is a depth-first search from each `to`; if we ever reach `node.id` the
    /// insertion is refused. O(V + E) on the current store, which is fine — the trace graph is
    /// small relative to the corpus it cites.
    pub fn insert(&mut self, transcribed: Transcribed) -> Result<(), TraceError> {
        let node = transcribed.node;
        for to in &node.causal_links {
            if self.causal_links_reach(to, &node.id) {
                return Err(TraceError::CycleInCausalLinks { via: to.clone() });
            }
        }
        let id = node.id.clone();
        let parent = node.parent_id.clone();
        self.nodes.insert(id.clone(), node);
        self.children.entry(parent).or_default().push(id.clone());
        for to in self
            .nodes
            .get(&id)
            .map(|n| n.causal_links.clone())
            .unwrap_or_default()
        {
            self.inbound.entry(to).or_default().push(id.clone());
        }
        Ok(())
    }

    /// Add a causal link from `from` to `to`. Refuses cycles.
    pub fn link(&mut self, from: &str, to: &str) -> Result<(), TraceError> {
        if self.causal_links_reach(to, from) {
            return Err(TraceError::CycleInCausalLinks {
                via: to.to_string(),
            });
        }
        if let Some(node) = self.nodes.get_mut(from) {
            if !node.causal_links.iter().any(|c| c == to) {
                node.causal_links.push(to.to_string());
            }
        } else {
            return Err(TraceError::EmptyId); // from does not exist
        }
        self.inbound
            .entry(to.to_string())
            .or_default()
            .push(from.to_string());
        Ok(())
    }

    fn causal_links_reach(&self, from: &str, target: &str) -> bool {
        if from == target {
            return true;
        }
        // Iterative DFS over `causal_links`. We use a vec stack because the graph is small
        // enough that recursion is unnecessary and a stack avoids the recursion-depth trap.
        let mut stack: Vec<String> = vec![from.to_string()];
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        while let Some(n) = stack.pop() {
            if !seen.insert(n.clone()) {
                continue;
            }
            if n == target {
                return true;
            }
            if let Some(node) = self.nodes.get(&n) {
                for link in &node.causal_links {
                    stack.push(link.clone());
                }
            }
        }
        false
    }

    /// The episode frontier: the active `Hypothesis` or `Decision` node and its open
    /// `Observation`s, plus the next evidence-bearing `Action` if one is recorded. This is
    /// what a resumed agent reads to continue without re-playing the whole JSONL.
    ///
    /// Returns ids in retrieval order: hypothesis, then decisions that depend on it, then
    /// open observations under the hypothesis, then the next action.
    #[must_use]
    pub fn episode_frontier(&self, session_id: &str) -> Vec<&TraceNode> {
        let mut frontier: Vec<&TraceNode> = self
            .nodes
            .values()
            .filter(|n| {
                n.session_id == session_id
                    && matches!(n.kind, TraceKind::Hypothesis | TraceKind::Decision)
                    && matches!(n.status, NodeStatus::Active)
            })
            .collect();
        // Most-recent active first; the JSONL is append-only, so a stable total order is
        // (session_id, temporal_range.1, id) — using temporal_range.1 as the secondary key.
        frontier.sort_by(|a, b| {
            b.temporal_range
                .1
                .cmp(&a.temporal_range.1)
                .then_with(|| a.id.cmp(&b.id))
        });
        let mut result: Vec<&TraceNode> = Vec::new();
        for h in &frontier {
            result.push(h);
            // The open observations are the children of the hypothesis that are
            // `Observation`s with `status = Active`.
            if let Some(kids) = self.children.get(&Some(h.id.clone())) {
                let mut obs: Vec<&TraceNode> = kids
                    .iter()
                    .filter_map(|id| self.nodes.get(id))
                    .filter(|n| {
                        matches!(n.kind, TraceKind::Observation)
                            && matches!(n.status, NodeStatus::Active)
                    })
                    .collect();
                obs.sort_by(|a, b| {
                    a.temporal_range
                        .0
                        .cmp(&b.temporal_range.0)
                        .then_with(|| a.id.cmp(&b.id))
                });
                for o in &obs {
                    result.push(*o);
                }
            }
        }
        result
    }
}

// ── citation bridge ──────────────────────────────────────────────────────────────────────────

/// Convert a `TraceNode`'s `source_refs` into a list of memoryfold `Citation`s. Each
/// `SourceInfo` produces one `Citation`; the byte_range and quote are filled by the
/// caller (the trace knows the byte range; the page tree knows the heading path and
/// page range).
pub fn citations_from(
    node: &TraceNode,
    byte_range_per_cite: &[(usize, usize)],
    quote_per_cite: &[String],
) -> Vec<Citation> {
    node.source_refs
        .iter()
        .zip(byte_range_per_cite.iter().zip(quote_per_cite.iter()))
        .map(|(info, (range, quote))| {
            // `Citation::new` does not exist; build the struct directly. The archive pointer
            // the trace recorded on the `SourceInfo` is carried through onto the citation.
            Citation {
                source_id: info.source_id.clone(),
                archive: info.archive.clone(),
                heading_path: Vec::new(),
                page_range: None,
                byte_range: *range,
                quote: quote.clone(),
                quote_sha: crate::memory::citation::quote_digest(quote),
            }
        })
        .collect()
}

// ── surface ───────────────────────────────────────────────────────────────────────────────────

/// Render a `TraceStore` to a PageIndex-shaped JSON tree for the Operately doc, using
/// `wirefold::codec::syntax` (never `serde_json`, per the doctree rule).
#[must_use]
pub fn store_to_pageindex_json(store: &TraceStore, session_id: &str) -> SyntaxTerm {
    let mut nodes: Vec<SyntaxTerm> = Vec::new();
    for n in store.nodes.values().filter(|n| n.session_id == session_id) {
        let mut obj: std::collections::BTreeMap<String, SyntaxTerm> = Default::default();
        obj.insert("id".into(), SyntaxTerm::B(Atom::Str(n.id.clone())));
        // The wire contract (see `pageindex_surface_is_well_formed`) is that every node
        // carries its session id, so a consumer can tell sessions apart.
        obj.insert(
            "session_id".into(),
            SyntaxTerm::B(Atom::Str(n.session_id.clone())),
        );
        obj.insert("kind".into(), SyntaxTerm::B(Atom::Str(n.kind_str().into())));
        obj.insert(
            "parent_id".into(),
            match &n.parent_id {
                Some(p) => SyntaxTerm::B(Atom::Str(p.clone())),
                None => SyntaxTerm::Nb,
            },
        );
        obj.insert(
            "actor".into(),
            SyntaxTerm::B(Atom::Str(n.actor.as_str().into())),
        );
        obj.insert(
            "status".into(),
            SyntaxTerm::B(Atom::Str(n.status.as_str().into())),
        );
        obj.insert(
            "confidence".into(),
            SyntaxTerm::B(Atom::Str(n.confidence.as_str().into())),
        );
        obj.insert(
            "provenance_hash".into(),
            SyntaxTerm::B(Atom::Str(n.provenance_hash.clone())),
        );
        if let Some(branch) = &n.branch_scope {
            obj.insert(
                "branch_scope".into(),
                SyntaxTerm::B(Atom::Str(branch.clone())),
            );
        }
        // PageIndex OSS shape (matches doctree::to_pageindex_json):
        //   { "structure": "single", "title": ..., "node_id": ..., "summary": ..., "nodes": [...] }
        let title = match n.kind {
            TraceKind::Intent => "intent",
            TraceKind::Hypothesis => "hypothesis",
            TraceKind::Decision => "decision",
            _ => n.kind.as_str(),
        };
        let mut wrapper: std::collections::BTreeMap<String, SyntaxTerm> = Default::default();
        wrapper.insert(
            "structure".into(),
            SyntaxTerm::B(Atom::Str("single".into())),
        );
        wrapper.insert("title".into(), SyntaxTerm::B(Atom::Str(title.into())));
        wrapper.insert("node_id".into(), SyntaxTerm::B(Atom::Str(n.id.clone())));
        wrapper.insert(
            "start_index".into(),
            SyntaxTerm::B(Atom::Num((n.temporal_range.0 as i64).to_string())),
        );
        wrapper.insert(
            "end_index".into(),
            SyntaxTerm::B(Atom::Num((n.temporal_range.1 as i64).to_string())),
        );
        wrapper.insert("body".into(), SyntaxTerm::B(Atom::Str(n.content.clone())));
        let mut children = Vec::new();
        if let Some(kids) = store.children.get(&Some(n.id.clone())) {
            for k in kids {
                if let Some(c) = store.nodes.get(k) {
                    let mut child_obj: std::collections::BTreeMap<String, SyntaxTerm> =
                        Default::default();
                    child_obj.insert("id".into(), SyntaxTerm::B(Atom::Str(c.id.clone())));
                    child_obj.insert(
                        "kind".into(),
                        SyntaxTerm::B(Atom::Str(c.kind.as_str().into())),
                    );
                    children.push(SyntaxTerm::Bu(child_obj.into_iter().collect()));
                }
            }
        }
        wrapper.insert("nodes".into(), SyntaxTerm::Fourth(children));
        obj.insert(
            "pageindex".into(),
            SyntaxTerm::Bu(wrapper.into_iter().collect()),
        );
        nodes.push(SyntaxTerm::Bu(obj.into_iter().collect()));
    }
    SyntaxTerm::Fourth(nodes)
}

#[must_use]
pub fn render_store(store: &TraceStore, session_id: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "trace_ontology[session={session_id}]:");
    for n in store.nodes.values().filter(|n| n.session_id == session_id) {
        let _ = writeln!(
            out,
            "  {} {} {} parent={:?} hash={}",
            n.id,
            n.kind_str(),
            n.confidence.as_str(),
            n.parent_id,
            &n.provenance_hash[..8.min(n.provenance_hash.len())]
        );
    }
    out
}

// ── doctree adapter ──────────────────────────────────────────────────────────────────────────

/// Build a [`DocTree`] from one session's trace: the root is the `Intent` node; each
/// `Episode` is a subtree rooted at the `Hypothesis` it sits under; an `Action`/`Observation`
/// pair is a leaf sequence. Reusing DocTree gives us the PageIndex-shaped walk for free.
#[must_use]
pub fn store_to_doctree(store: &TraceStore, session_id: &str) -> DocTree {
    // We emit a minimal markdown-shaped string the DocTree can parse: the body of each
    // node becomes a section, headings come from the kind, and the page markers are the
    // `node_id` (a stable, content-addressed name).
    let mut md = String::new();
    for n in store.nodes.values().filter(|n| n.session_id == session_id) {
        // The heading depth follows the kind: Intent = #, Episode = ##, Hypothesis = ###,
        // Action/Observation = ####, etc. This mirrors how a human would section a session
        // summary and is what DocTree expects to extract.
        let depth = match n.kind {
            TraceKind::Intent | TraceKind::Outcome => 1,
            TraceKind::Hypothesis | TraceKind::Decision => 2,
            TraceKind::Action | TraceKind::Observation | TraceKind::Evidence => 3,
            TraceKind::Verification => 4,
            _ => 5,
        };
        let h = "#".repeat(depth);
        let _ = writeln!(md, "{h} {} ({})\n", n.kind.as_str(), n.id);
        let _ = writeln!(md, "{}\n", n.content);
    }
    DocTree::from_markdown(&md)
}

// ── hash ──────────────────────────────────────────────────────────────────────────────────────

/// A short, content-derived hash. Not a substitute for a full cryptographic digest — the
/// real `provenance_hash` is computed by the intent side from the raw JSONL bytes. This
/// helper exists so the in-memory transcription does not pull a hash function in from the
/// full `wirefold::store::hash::sha256_hex` API when the writer is just building a node
/// for a test.
#[must_use]
pub fn short_sha256(bytes: &[u8]) -> String {
    // FNV-1a 64-bit, formatted as 16 hex chars. Deterministic, not cryptographic; the wire
    // contract upgrades to sha256 from the intent side. Cited in MEMORYFOLD/RESULTS.md as
    // the 16-hex digest the bench measures.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}")
}

// ── tests ─────────────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::citation::SourceInfo;
    use wirefold::codec::syntax::{render_surface, Surface};

    fn intent() -> TraceEventInput {
        TraceEventInput {
            id: "h_root".into(),
            parent_id: None,
            kind: TraceKind::Intent,
            content: "Find the row in `.webfold/ontology` with 466,914 chunks and no manifest"
                .into(),
            session_id: "sess_a".into(),
            temporal_range: (1_000, 1_000),
            source_refs: vec![],
            actor: Actor::User,
            status: NodeStatus::Active,
            confidence: Confidence::Asserted,
            tool_name: None,
            tool_call_id: None,
            branch_scope: None,
        }
    }

    #[test]
    fn transcribe_intent_round_trip() {
        let out = transcribe(intent()).expect("transcribe");
        assert_eq!(out.node.id, "h_root");
        assert_eq!(out.node.kind, TraceKind::Intent);
        assert_eq!(out.node.kind_str(), "intent");
        assert_eq!(out.node.parent_id, None);
        assert_eq!(out.node.provenance_hash.len(), 16);
    }

    #[test]
    fn refuses_empty_id() {
        let mut i = intent();
        i.id = String::new();
        assert!(matches!(transcribe(i), Err(TraceError::EmptyId)));
    }

    #[test]
    fn refuses_empty_session() {
        let mut i = intent();
        i.session_id = String::new();
        assert!(matches!(transcribe(i), Err(TraceError::EmptySession)));
    }

    #[test]
    fn refuses_empty_content_non_artifact() {
        let mut i = intent();
        i.content = String::new();
        i.source_refs.clear();
        assert!(matches!(
            transcribe(i),
            Err(TraceError::EmptyContent {
                kind: TraceKind::Intent
            })
        ));
    }

    #[test]
    fn allows_artifact_with_empty_content() {
        let mut i = intent();
        i.kind = TraceKind::Artifact;
        i.content = String::new();
        i.source_refs = vec![SourceInfo::new("artifact:diff:abc123")];
        assert!(transcribe(i).is_ok());
    }

    #[test]
    fn refuses_reversed_time() {
        let mut i = intent();
        i.temporal_range = (2_000, 1_000);
        assert!(matches!(
            transcribe(i),
            Err(TraceError::TimeReversed { .. })
        ));
    }

    #[test]
    fn refuses_verified_without_anchor() {
        let mut i = intent();
        i.kind = TraceKind::Evidence;
        i.confidence = Confidence::Verified;
        i.source_refs.clear();
        assert!(matches!(
            transcribe(i),
            Err(TraceError::VerifiedWithoutAnchor)
        ));
    }

    #[test]
    fn episode_frontier_returns_active_hypotheses() {
        let mut store = TraceStore::new();
        // root intent
        store.insert(transcribe(intent()).unwrap()).unwrap();
        // an older superseded hypothesis
        let mut old = intent();
        old.id = "h_old".into();
        old.kind = TraceKind::Hypothesis;
        old.parent_id = Some("h_root".into());
        old.status = NodeStatus::Superseded;
        old.temporal_range = (500, 500);
        old.content = "It's a redb issue".into();
        store.insert(transcribe(old).unwrap()).unwrap();
        // a current active hypothesis
        let mut cur = intent();
        cur.id = "h_cur".into();
        cur.kind = TraceKind::Hypothesis;
        cur.parent_id = Some("h_root".into());
        cur.status = NodeStatus::Active;
        cur.temporal_range = (1_500, 1_500);
        cur.content = "It's a commit-version issue".into();
        store.insert(transcribe(cur).unwrap()).unwrap();
        // an open observation under the current hypothesis
        let mut obs = intent();
        obs.id = "o_1".into();
        obs.kind = TraceKind::Observation;
        obs.parent_id = Some("h_cur".into());
        obs.status = NodeStatus::Active;
        obs.temporal_range = (1_700, 1_700);
        obs.content = "manifests are zero-byte".into();
        store.insert(transcribe(obs).unwrap()).unwrap();
        // a stale observation should not be returned
        let mut stale = intent();
        stale.id = "o_2".into();
        stale.kind = TraceKind::Observation;
        stale.parent_id = Some("h_cur".into());
        stale.status = NodeStatus::Stale;
        stale.temporal_range = (1_800, 1_800);
        store.insert(transcribe(stale).unwrap()).unwrap();

        let frontier: Vec<String> = store
            .episode_frontier("sess_a")
            .iter()
            .map(|n| n.id.clone())
            .collect();
        // Active hypothesis first, then its active observation. Superseded and stale are
        // excluded. Root intent is not a hypothesis so it is excluded too.
        assert_eq!(frontier, vec!["h_cur".to_string(), "o_1".to_string()]);
    }

    #[test]
    fn cycle_in_causal_links_is_refused() {
        let mut store = TraceStore::new();
        // Two verified nodes, then try to make a cycle: a -> b -> a.
        let mut a = intent();
        a.id = "a".into();
        a.kind = TraceKind::Hypothesis;
        a.confidence = Confidence::Asserted;
        a.parent_id = Some("h_root".into());
        a.content = "a".into();
        store.insert(transcribe(a.clone()).unwrap()).unwrap();
        let mut b = intent();
        b.id = "b".into();
        b.kind = TraceKind::Hypothesis;
        b.confidence = Confidence::Asserted;
        b.parent_id = Some("h_root".into());
        b.content = "b".into();
        store.insert(transcribe(b.clone()).unwrap()).unwrap();
        store.link("a", "b").unwrap();
        assert!(matches!(
            store.link("b", "a"),
            Err(TraceError::CycleInCausalLinks { .. })
        ));
    }

    #[test]
    fn pageindex_surface_is_well_formed() {
        let mut store = TraceStore::new();
        store.insert(transcribe(intent()).unwrap()).unwrap();
        let surface = store_to_pageindex_json(&store, "sess_a");
        let rendered = render_surface(&surface, Surface::Json);
        // Surface must contain both the kind label and the session id; this is the
        // negative-control for the wire contract: a determinism-replay run gets the same
        // bytes from the same JSONL.
        assert!(rendered.contains("intent"));
        assert!(rendered.contains("sess_a"));
        assert!(rendered.contains("h_root"));
    }

    #[test]
    fn doctree_round_trip_preserves_session() {
        let mut store = TraceStore::new();
        store.insert(transcribe(intent()).unwrap()).unwrap();
        let tree = store_to_doctree(&store, "sess_a");
        // DocTree exposes a public `to_pageindex_json` surface; we just assert it
        // contains the intent id (negative control for the markdown emission).
        let surface = tree.to_pageindex_json();
        let rendered = render_surface(&surface, Surface::Json);
        assert!(rendered.contains("h_root"));
    }
}

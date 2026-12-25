//! memoryfold-mcp: `MemoryStore` as a stdio MCP server, with a **durable** journal.
//!
//! Tools:
//! - `memory_record { text, scope?, source? }`: ingest through `MemOpsPolicy`; persisted.
//! - `memory_recall { query, scope?, limit? }`: fused retrieval; persisted snapshot.
//! - `memory_forget { id }`: retract; persisted.
//! - `doc_index { doc_id, path? | text?, format? }`: build a PageIndex-shaped document tree;
//!   the doc text is journaled, so the index survives the source file moving.
//! - `doc_search { query, doc_id?, beam?, max_hits? }`: PageIndex tree walk.
//! - `import-orphans [--dry-run] [--kvlog PATH]...`: fold the legacy JSONL stores and orphan kvlog memory
//!   stores into the canonical `<dir>/memoryfold.kvlog`. The memoryfold-named orphans under `$HOME` are found on
//!   their own; stores that earlier agents wrote under other names are passed explicitly (`--kvlog PATH`, the
//!   tool's `kvlog_paths`, or the `MEMORYFOLD_LEGACY_KVLOG` path list). Idempotent: re-runs add zero events
//!   because the canonical store is the only writer.
//!
//! # Persistence contract (every clause is exercised by the tests in this file and in
//! `journal::tests`; mutation controls in `TEST-PLAN.md` keep the controls honest)
//!
//! 1. **No silent loss.** [`KvlogJournal::open`] refuses to start without a writable journal
//!    unless `MEMORYFOLD_EPHEMERAL=1` says so; every write acquires the `flock`, writes the
//!    line, calls `sync_data`, then releases. A failure at any step is a tool error and the
//!    in-memory mutation is rolled back. Replies always carry `"durable": true` only once the
//!    line is on disk.
//! 2. **One global id space.** Ids are allocated under the `flock` from the highest journal
//!    `id` recorded. Every writer replays the journal under the lock first, so two processes
//!    never collide; `memory_forget {id}` addresses the same record in every session.
//! 3. **Replay applies the recorded decision.** v3 lines carry `id`, `decision` and
//!    `supersedes`; replay applies exactly that, never the current policy. A policy change
//!    in a future build cannot rewrite history.
//! 4. **`doc` lines carry content.** The doc text is the journal value; the path is
//!    provenance only. Re-indexing the same `doc_id` replaces the tree at replay.
//! 5. **One canonical store path.** `$MEMORYFOLD_STORE` overrides the dir; default
//!    `$XDG_DATA_HOME/memoryfold` (or `~/.local/share/memoryfold`). The file is
//!    `memoryfold/memoryfold.kvlog` (a kleis `.kvlog` collection, the iotadb kvlog spec twin).
//!
//! Protocol: MCP over stdio, one JSON-RPC message per line. `initialize`, `tools/list`,
//! `tools/call`, `ping`; notifications are accepted silently.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use iotadb::memory::access::{
    Access, CapturingAudit, Identity, LaunchEnvAuthorizer, QueryContext, RetrievalAuthorizer,
};
use iotadb::memory::claim_book::{ClaimBook, ClaimState};
use iotadb::memory::claims::{
    is_claim_key, keys as ckeys, status_after, Evidence, LinkIndex, Status, Triple,
};
use iotadb::memory::claims_published::{keys as pkeys, published_from_metadata};
use iotadb::memory::doctree::{render_tree, DocTree, WalkParams};
use iotadb::memory::journal::{
    Journal, JournalEvent, JsonlJournal, KvlogJournal, RecordDecision, KVLOG_COLL,
};
use iotadb::memory::transcript::{recent_transcripts, transcript_tree};
use iotadb::memory::{FusionModel, MemOpsPolicy, MemoryOp, MemoryRecord, MemoryStore};
use serde_json::{json, Value};

const PROTOCOL: &str = "2025-06-18";

/// Canonical store path: `$MEMORYFOLD_STORE` (dir) or `$XDG_DATA_HOME/memoryfold` /
/// `~/.local/share/memoryfold`. The AOF is `<dir>/memoryfold.kvlog`. Pure in
/// [`store_dir_from`] so the precedence is testable without mutating the process
/// environment (env mutation in tests races other tests on the same process).
fn store_dir() -> PathBuf {
    store_dir_from(
        env::var("MEMORYFOLD_STORE").ok(),
        env::var("XDG_DATA_HOME").ok(),
        env::var("HOME").ok(),
    )
}

fn store_dir_from(store: Option<String>, xdg: Option<String>, home: Option<String>) -> PathBuf {
    if let Some(p) = store {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Some(xdg) = xdg {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("memoryfold");
        }
    }
    PathBuf::from(home.unwrap_or_else(|| ".".into())).join(".local/share/memoryfold")
}

fn today() -> usize {
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        / 86_400) as usize
}

struct Server {
    store: MemoryStore,
    fusion: FusionModel,
    policy: MemOpsPolicy,
    /// Who this process is. Built once at startup from the launch environment; the JSON
    /// request never reaches it.
    identity: Identity,
    /// The authorizer seam. Telos/conduit supplies the Cedar-backed implementation; this
    /// process uses the launch-environment one until that slice lands.
    authorizer: Box<dyn RetrievalAuthorizer>,
    /// The one decision per query, kept for the reply.
    audit: CapturingAudit,
    /// record id -> (scope, source, retracted)
    meta: HashMap<usize, (String, Option<String>, bool)>,
    /// None only in explicit ephemeral mode (tests, `MEMORYFOLD_EPHEMERAL=1`).
    journal: Option<KvlogJournal>,
    next_id: usize,
    docs: HashMap<String, (DocTree, Option<String>)>,
    /// Track the highest doc seq so re-indexing is detectable (we don't re-emit if the
    /// doc_id hasn't changed since the last `doc` line — the journal line itself is the
    /// truth, this is just an in-memory mirror of `docs`).
    warnings: Vec<String>,
    /// What the last replay applied through (so we don't double-apply events on every
    /// tool call). A `Vec` length is enough — events are append-only and we apply in order.
    applied_through: usize,
    /// The claim chains. Rebuilt only by replay of journal events; no tool sets it.
    book: ClaimBook,
    /// The calibrated abstain threshold for `memory_recall`: below it the reply is
    /// an abstention. `None` keeps the pre-abstention behaviour (every ranking is
    /// returned). The default is the E2 calibration; see `iotadb::memory::abstain`.
    abstain_threshold: Option<f32>,
}

impl Server {
    /// An ephemeral server: every write reply says `"durable": false` and the process
    /// prints the reason to stderr. Only for tests and the explicit
    /// `MEMORYFOLD_EPHEMERAL=1` mode.
    fn ephemeral() -> Self {
        Server {
            store: MemoryStore::from_records(Vec::new()),
            fusion: FusionModel::default(),
            policy: MemOpsPolicy::default(),
            identity: Identity::from_launch_env(),
            authorizer: Box::new(LaunchEnvAuthorizer),
            audit: CapturingAudit::new(),
            meta: HashMap::new(),
            journal: None,
            next_id: 0,
            docs: HashMap::new(),
            warnings: Vec::new(),
            applied_through: 0,
            book: ClaimBook::new(),
            abstain_threshold: Some(iotadb::memory::abstain::CALIBRATED_ABSTAIN_THRESHOLD),
        }
    }

    /// Replace the calibrated abstain threshold. `None` restores the pre-abstention
    /// reply (no `abstained` field, every hit returned); `Some(t)` abstains when the
    /// best eligible score is below `t`.
    fn with_abstain_threshold(mut self, threshold: Option<f32>) -> Self {
        self.abstain_threshold = threshold;
        self
    }

    /// Open the canonical store, replay it, and apply every event. Returns an error if the
    /// store cannot be opened — the caller decides whether to fall back to ephemeral mode
    /// (`MEMORYFOLD_EPHEMERAL=1`).
    fn open(dir: &Path) -> Result<Self, String> {
        let mut server = Server::ephemeral();
        let mut journal = KvlogJournal::open(dir, KVLOG_COLL)?;
        // Replay once to seed the in-memory mirror; failures here are the fail-closed
        // surface for the load step (the journal file exists but is unreadable).
        let events = journal.replay()?;
        server.journal = Some(journal);
        server.apply_events(&events)?;
        server.print_startup_warning_if_any();
        Ok(server)
    }

    /// Re-read the journal under the lock, then apply any events we have not yet applied
    /// (other processes may have written since we last looked). Must be called under
    /// `journal_lock()` to be race-free.
    fn refresh_and_apply(&mut self) -> Result<(), String> {
        let Some(j) = self.journal.as_mut() else {
            return Ok(());
        };
        let events = j.replay()?;
        self.apply_events(&events)
    }

    /// Apply every event with `index >= applied_through` in `events`. Idempotent.
    fn apply_events(&mut self, events: &[JournalEvent]) -> Result<(), String> {
        for (i, ev) in events.iter().enumerate() {
            if i < self.applied_through {
                continue;
            }
            self.apply_one(ev.clone());
            self.applied_through = i + 1;
        }
        Ok(())
    }

    fn apply_one(&mut self, ev: JournalEvent) {
        match ev {
            JournalEvent::Record {
                id,
                decision,
                text,
                scope,
                source,
                session,
                metadata,
                access,
            } => {
                // Old lines carry no tenant: the launch tenant applies on replay.
                let access = if access.tenant.is_empty() {
                    Access {
                        tenant: self.identity.tenant.clone(),
                        ..access
                    }
                } else {
                    access
                };
                // Pad the store so the assigned id matches the journal's id (defends
                // against a writer that allocated a future id we haven't seen yet — the
                // journal seq+id monotonically increase, so this is only the case for
                // a partially-replayed legacy store where ids were re-derived).
                while self.store.len() < id {
                    self.store.add(MemoryRecord::from_text(
                        self.store.len(),
                        0,
                        0,
                        None,
                        false,
                        "",
                    ));
                }
                let op = match &decision {
                    RecordDecision::Add => MemoryOp::Add,
                    RecordDecision::Supersede { supersedes } => MemoryOp::Supersede {
                        supersedes: *supersedes,
                    },
                    RecordDecision::Noop { .. } => MemoryOp::Noop {
                        duplicate_of: id.saturating_sub(1),
                    },
                };
                let record = MemoryRecord::from_text(id, session, 0, source.clone(), false, &text)
                    .with_metadata_pairs(metadata.clone())
                    .with_access(access);
                self.store.apply_recorded(record, &op);
                if !matches!(decision, RecordDecision::Noop { .. }) {
                    self.book.apply_record(id, &metadata, &source);
                }
                self.meta.insert(id, (scope.clone(), source, false));
                if id >= self.next_id {
                    self.next_id = id + 1;
                }
            }
            JournalEvent::Forget { id } => {
                self.book.retract(id);
                if let Some(m) = self.meta.get_mut(&id) {
                    m.2 = true;
                }
                self.store.retract(id);
            }
            JournalEvent::Doc {
                doc_id,
                text,
                path,
                format,
            } => {
                if let Some(text) = text {
                    let tree = build_tree(&text, &format);
                    self.docs.insert(doc_id, (tree, path));
                } else {
                    self.warnings.push(format!(
                        "doc `{doc_id}` was indexed by path only and the text is missing; the document is NOT searchable until re-indexed with text"
                    ));
                }
            }
            // The citation ledger is replayed by `CitationLedger::open`, never by the memory
            // store: it indexes passages, it is not a record.
            JournalEvent::Ledger(_) => {}
        }
    }

    fn durable(&self) -> bool {
        self.journal.is_some()
    }

    /// The scope an ingest is stored under: the requested one only when the identity holds
    /// it, else `global`. The reply says which was stored.
    fn stored_scope(&self, requested: Option<&str>) -> String {
        match requested {
            Some(s) if self.identity.scopes.iter().any(|x| x == s || x == "*") => s.to_string(),
            _ => "global".to_string(),
        }
    }

    /// The ACL an ingest is stamped with: from the identity, never from the request.
    fn access_for(&self, scope: &str) -> Access {
        Access::namespace(self.identity.tenant.clone(), scope)
    }

    /// The one query context for one request: the process identity plus the payload scope
    /// FILTER (never a claim).
    fn query_context<'a>(&'a self, scope: Option<&'a str>) -> QueryContext<'a> {
        QueryContext {
            identity: self.identity.clone(),
            authorizer: &*self.authorizer,
            audit: &self.audit,
            payload_scope: scope,
        }
    }

    /// Render the one decision of the last query into a reply.
    fn render_decision(&self, reply: &mut Value) {
        if let Some(d) = self.audit.last() {
            reply["decision"] = json!({
                "allowed": d.allowed,
                "reason": d.reason,
                "policy_versions": d.policy_versions,
                "decision_id": d.decision_id_hex(),
                "resource": d.resource,
            });
            if !d.allowed {
                // The refusal names the SOURCE, never the content.
                reply["denied"] = json!(d.resource);
                reply["memories"] = json!([]);
            }
        }
    }

    fn print_startup_warning_if_any(&self) {
        for w in &self.warnings {
            eprintln!("memoryfold-mcp: warning: {w}");
        }
    }

    fn record(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        // Identity is not an argument. A request that carries it is refused by name.
        for key in ["tenant", "principal", "access", "readers"] {
            if args.get(key).is_some() {
                return Err(format!(
                    "`{key}` is not a memory_record argument: the identity comes from the launch context / verified key, never from the request"
                ));
            }
        }
        let mut metadata: Vec<(String, String)> = Vec::new();
        match args.get("metadata") {
            None | Some(Value::Null) => {}
            Some(Value::Object(md)) => {
                for (k, v) in md {
                    if is_claim_key(k) {
                        return Err(format!("metadata key `{k}` is in the claim namespace and cannot be set through memory_record; use claim_add and claim_evidence"));
                    }
                    let v = v
                        .as_str()
                        .ok_or_else(|| format!("metadata value for `{k}` must be a string"))?;
                    metadata.push((k.clone(), v.to_string()));
                }
            }
            Some(_) => return Err("`metadata` must be an object of strings".into()),
        }
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .ok_or("`text` is required")?
            .to_string();
        let requested_scope = args.get("scope").and_then(Value::as_str);
        let scope = self.stored_scope(requested_scope);
        let access = self.access_for(&scope);
        let source = args
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_string);
        let session = today();

        // Pull any new events from other processes first so the policy's candidate tail
        // is current (this is the read step in the read-modify-write below).
        self.refresh_and_apply()?;
        let id = self.next_id;
        let record = MemoryRecord::from_text(id, session, 0, source.clone(), false, &text)
            .with_metadata_pairs(metadata.clone())
            .with_access(access.clone());
        let op = self.store.decide(&record, &self.policy);
        let outcome = match &op {
            MemoryOp::Add => json!({"op": "add", "id": id}),
            MemoryOp::Noop { duplicate_of } => json!({"op": "noop", "duplicate_of": duplicate_of}),
            MemoryOp::Supersede { supersedes } => {
                json!({"op": "supersede", "id": id, "supersedes": supersedes})
            }
        };

        // Durable first; only then change memory. A failed write leaves nothing applied.
        if !matches!(op, MemoryOp::Noop { .. }) {
            let decision = match &op {
                MemoryOp::Add => RecordDecision::Add,
                MemoryOp::Supersede { supersedes } => RecordDecision::Supersede {
                    supersedes: *supersedes,
                },
                MemoryOp::Noop { .. } => unreachable!(),
            };
            let event = JournalEvent::Record {
                id,
                decision,
                text: text.clone(),
                scope: scope.clone(),
                source: source.clone(),
                session,
                metadata: metadata.clone(),
                access: access.clone(),
            };
            let (seq, new_id) = match self.journal.as_mut() {
                Some(j) => j.append(event)?,
                None => (0, id),
            };
            // Apply to in-memory state. The journal allocator assigned `new_id`, which
            // MUST equal the `id` we predicted (id is the next free one because we
            // refreshed first).
            debug_assert_eq!(new_id, id);
            self.store.apply_recorded(
                MemoryRecord::from_text(id, session, 0, source.clone(), false, &text)
                    .with_metadata_pairs(metadata.clone())
                    .with_access(access.clone()),
                &op,
            );
            self.meta.insert(id, (scope.clone(), source, false));
            self.next_id = id + 1;
            let _ = seq; // surfaced in the reply below for callers that want the journal seq
            let mut out = outcome;
            out["durable"] = json!(self.durable());
            out["seq"] = json!(seq);
            out["scope"] = json!(scope);
            if !self.durable() {
                out["warning"] = json!(
                    "EPHEMERAL store: this memory is NOT saved and is lost when the server exits"
                );
            }
            return Ok(out);
        }
        // Noop: do not journal, do not advance the id, but still return a useful reply.
        let mut out = outcome;
        out["durable"] = json!(self.durable());
        if !self.durable() {
            out["warning"] = json!(
                "EPHEMERAL store: this memory is NOT saved and is lost when the server exits"
            );
        }
        Ok(out)
    }

    fn recall(&mut self, args: &Value) -> Result<Value, String> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.trim().is_empty())
            .ok_or("`query` is required")?;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(8)
            .clamp(1, 50) as usize;
        let scope = args.get("scope").and_then(Value::as_str);
        for key in ["tenant", "principal", "access", "readers"] {
            if args.get(key).is_some() {
                return Err(format!(
                    "`{key}` is not a memory_recall argument: the identity comes from the launch context / verified key, never from the request"
                ));
            }
        }
        // Pull any new events so the search sees what other processes just wrote.
        self.refresh_and_apply()?;
        self.audit.clear();
        // ONE decision for this query, recorded by the store before any ranking. The payload
        // `scope` is a filter inside the identity's scopes, never a claim.
        let ctx = self.query_context(scope);
        let hits = self
            .store
            .search(&ctx, query, today(), limit * 4, &self.fusion);
        let mut out = Vec::new();
        for hit in hits {
            let Some((rec_scope, source, retracted)) = self.meta.get(&hit.id) else {
                continue;
            };
            if *retracted || scope.is_some_and(|s| s != rec_scope) {
                continue;
            }
            let Some(record) = self.store.record(hit.id) else {
                continue;
            };
            out.push(json!({
                "id": hit.id, "score": hit.score, "scope": rec_scope, "source": source,
                "day": record.session, "text": record.text,
            }));
            if out.len() >= limit {
                break;
            }
        }
        let mut reply = json!({
            "memories": out,
            "store_size": self.store.len(),
            "durable": self.durable(),
            "store_path": self.store_path_for_reply(),
            "store_kind": "kvlog",
        });
        self.render_decision(&mut reply);
        if let Some(threshold) = self.abstain_threshold {
            let top = reply["memories"]
                .as_array()
                .and_then(|m| m.first())
                .and_then(|m| m.get("score"))
                .and_then(Value::as_f64)
                .map(|s| s as f32);
            let abstained = iotadb::memory::abstain::abstains(top, Some(threshold));
            if abstained {
                reply["memories"] = json!([]);
            }
            reply["abstained"] = json!(abstained);
            reply["threshold"] = json!(threshold);
        }
        if !self.warnings.is_empty() {
            reply["warnings"] = json!(self.warnings);
        }
        Ok(reply)
    }

    fn doc_index(&mut self, args: &Value) -> Result<Value, String> {
        let doc_id = args
            .get("doc_id")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
            .ok_or("`doc_id` is required")?
            .to_string();
        let format = args
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("markdown")
            .to_string();
        let path = args.get("path").and_then(Value::as_str).map(str::to_string);
        let text = match (&path, args.get("text").and_then(Value::as_str)) {
            (Some(path), _) => {
                fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?
            }
            (None, Some(text)) => text.to_string(),
            (None, None) => return Err("give `path` or `text`".into()),
        };
        let tree = build_tree(&text, &format);
        let nodes = tree.len();
        let outline: String = render_tree(&tree).chars().take(4000).collect();
        // Refresh first so the journal's next seq is current.
        self.refresh_and_apply()?;
        let (seq, _id) = match self.journal.as_mut() {
            Some(j) => j.append(JournalEvent::Doc {
                doc_id: doc_id.clone(),
                text: Some(text.clone()),
                path: path.clone(),
                format: format.clone(),
            })?,
            None => (0, 0),
        };
        self.docs.insert(doc_id.clone(), (tree, path));
        let mut reply = json!({
            "doc_id": doc_id,
            "nodes": nodes,
            "outline": outline,
            "durable": self.durable(),
            "seq": seq,
            "store_path": self.store_path_for_reply(),
            "store_kind": "kvlog",
        });
        if !self.durable() {
            reply["warning"] = json!(
                "EPHEMERAL store: this document is NOT saved and is lost when the server exits"
            );
        }
        Ok(reply)
    }

    fn doc_search(&mut self, args: &Value) -> Result<Value, String> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.trim().is_empty())
            .ok_or("`query` is required")?;
        let only = args.get("doc_id").and_then(Value::as_str);
        let mut params = WalkParams::default();
        if let Some(beam) = args.get("beam").and_then(Value::as_u64) {
            params.beam = beam.clamp(1, 32) as usize;
        }
        if let Some(max) = args.get("max_hits").and_then(Value::as_u64) {
            params.max_hits = max.clamp(1, 50) as usize;
        }
        // Refresh so a doc_index from another process is visible.
        self.refresh_and_apply()?;
        let mut hits = Vec::new();
        for (doc_id, (tree, _)) in &self.docs {
            if only.is_some_and(|o| o != doc_id) {
                continue;
            }
            for hit in tree.search(query, params) {
                let text: String = tree.section_text(hit.node_id).chars().take(1500).collect();
                hits.push(json!({
                    "doc_id": doc_id, "node_id": hit.node_id, "score": hit.score,
                    "title": hit.title, "heading_path": hit.heading_path,
                    "pages": [hit.page_range.start, hit.page_range.end],
                    "bytes": [hit.byte_range.0, hit.byte_range.1], "text": text,
                }));
            }
        }
        hits.sort_by(|a, b| {
            b["score"]
                .as_f64()
                .partial_cmp(&a["score"].as_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(params.max_hits);
        let mut reply = json!({
            "hits": hits,
            "documents": self.docs.len(),
            "store_path": self.store_path_for_reply(),
            "store_kind": "kvlog",
        });
        if !self.warnings.is_empty() {
            reply["warnings"] = json!(self.warnings);
        }
        Ok(reply)
    }

    /// Search the raw agent session transcripts and return only the matching TURNS.
    ///
    /// One indexer owns the raw session dirs: the agent never opens a transcript itself, and
    /// never receives a whole one — only the turns that match. The read per transcript is
    /// bounded (from the END, so the turns returned are the most recent ones) and the reply
    /// says when a transcript was cut.
    fn session_search(&mut self, args: &Value) -> Result<Value, String> {
        let query = args
            .get("query")
            .and_then(Value::as_str)
            .filter(|q| !q.trim().is_empty())
            .ok_or("`query` is required")?
            .to_string();
        let providers: Vec<String> = args
            .get("provider")
            .and_then(Value::as_str)
            .map(|p| vec![p.to_owned()])
            .unwrap_or_default();
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(25)
            .clamp(1, 200) as usize;
        let max_hits = args
            .get("max_hits")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(1, 50) as usize;
        let max_bytes = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .unwrap_or(8 * 1024 * 1024)
            .clamp(64 * 1024, 64 * 1024 * 1024) as usize;
        let home = PathBuf::from(env::var("HOME").unwrap_or_default());
        let files = recent_transcripts(&home, &providers, limit);
        let params = WalkParams {
            max_hits,
            ..WalkParams::default()
        };
        let mut hits: Vec<Value> = Vec::new();
        let mut scanned = 0usize;
        let mut truncated = 0usize;
        for file in &files {
            let Some((text, was_truncated)) = read_tail(file, max_bytes) else {
                continue;
            };
            scanned += 1;
            if was_truncated {
                truncated += 1;
            }
            let tree = transcript_tree(&text);
            for hit in tree.search(&query, params) {
                hits.push(json!({
                    "session": file.to_string_lossy(),
                    "score": hit.score,
                    "title": hit.title,
                    "heading_path": hit.heading_path,
                    "truncated": was_truncated,
                    "text": tree.section_text(hit.node_id),
                }));
            }
        }
        hits.sort_by(|a, b| {
            b["score"]
                .as_f64()
                .unwrap_or(0.0)
                .partial_cmp(&a["score"].as_f64().unwrap_or(0.0))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(max_hits);
        Ok(json!({
            "hits": hits,
            "scanned_transcripts": scanned,
            "truncated_transcripts": truncated,
            "max_bytes_per_transcript": max_bytes,
            "providers": providers,
        }))
    }

    fn forget(&mut self, args: &Value) -> Result<Value, String> {
        let id = args
            .get("id")
            .and_then(Value::as_u64)
            .ok_or("`id` is required")? as usize;
        // Refresh so we know whether the id is still live.
        self.refresh_and_apply()?;
        match self.meta.get(&id) {
            Some((_, _, false)) => {}
            Some((_, _, true)) => return Err(format!("memory {id} is already retracted")),
            None => {
                return Err(format!(
                    "unknown memory id {id} (store has {} records)",
                    self.store.len()
                ))
            }
        }
        let (seq, _id) = match self.journal.as_mut() {
            Some(j) => j.append(JournalEvent::Forget { id })?,
            None => (0, id),
        };
        self.store.retract(id);
        if let Some(m) = self.meta.get_mut(&id) {
            m.2 = true;
        }
        Ok(json!({
            "retracted": true,
            "id": id,
            "seq": seq,
            "durable": self.durable(),
            "store_path": self.store_path_for_reply(),
            "store_kind": "kvlog",
        }))
    }

    // ── claim ledger ────────────────────────────────────────────────────────────────
    //
    // A claim is an ordinary record whose metadata carries the `claim.*` keys; the chains live in `ClaimBook`
    // (`iotadb::memory::claim_book`). Status is never read from a stored key. The only writers of `claim.*` keys are
    // the claim tools below; the generic `memory_record` refuses them.

    /// Write one event durably and then apply it through replay, so memory only ever holds what the journal holds.
    fn commit(&mut self, event: JournalEvent) -> Result<u64, String> {
        match self.journal.as_mut() {
            Some(j) => {
                let (seq, _) = j.append(event)?;
                self.refresh_and_apply()?;
                Ok(seq)
            }
            None => {
                self.apply_one(event);
                self.applied_through += 1;
                Ok(0)
            }
        }
    }

    fn claim_metadata(
        root: usize,
        prev: Option<usize>,
        t: &Triple,
        status: Status,
        log: &[Evidence],
        last: Option<Evidence>,
        note: Option<&str>,
    ) -> Vec<(String, String)> {
        let mut m = vec![
            (ckeys::ROOT.to_string(), root.to_string()),
            (ckeys::SUBJECT.to_string(), t.subject.clone()),
            (ckeys::RELATION.to_string(), t.relation.clone()),
            (ckeys::OBJECT.to_string(), t.object.clone()),
            (ckeys::VALID_TIME.to_string(), t.time.to_string()),
            (ckeys::STATUS.to_string(), status.name().to_string()),
            (
                ckeys::LOG.to_string(),
                log.iter().map(|e| e.encode()).collect::<Vec<_>>().join(";"),
            ),
        ];
        if let Some(p) = prev {
            m.push((ckeys::PREV.to_string(), p.to_string()));
        }
        if let Some(e) = last {
            m.push((ckeys::EVIDENCE.to_string(), e.encode()));
        }
        if let Some(n) = note {
            m.push(("claim.note".to_string(), n.to_string()));
        }
        m
    }

    fn refuse_claim_keys(args: &Value) -> Result<(), String> {
        if let Some(o) = args.as_object() {
            for k in o.keys() {
                if is_claim_key(k) {
                    return Err(format!("`{k}` is in the claim namespace and cannot be set by a caller; claim status is computed from evidence by the claim tools"));
                }
            }
        }
        Ok(())
    }

    fn claim_add(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        if let Some(Value::Object(md)) = args.get("metadata") {
            Self::refuse_claim_keys(&Value::Object(md.clone()))?;
        }
        let text_arg = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| format!("`{k}` is required"))
        };
        let subject = text_arg("subject")?;
        let relation = text_arg("relation")?;
        let object = text_arg("object")?;
        let time = match args.get("valid_time") {
            Some(Value::Number(n)) => n.as_u64(),
            Some(Value::String(s)) => s.trim().parse::<u64>().ok(),
            _ => None,
        }
        .ok_or("`valid_time` is required: a non-negative integer such as a year or an epoch day")?;
        let source_id = args
            .get("source_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let triple = Triple {
            subject,
            relation,
            object,
            time,
        };
        let ignored_status = args.get("status").is_some();

        self.refresh_and_apply()?;
        if let Some((root, c)) = self.book.by_triple(&triple) {
            {
                if !c.retracted {
                    return Ok(json!({
                        "claim_id": root, "existing": true, "status": c.status().name(),
                        "durable": self.durable(),
                    }));
                }
            }
        }
        let id = self.next_id;
        let text = format!("{} {} {}", triple.subject, triple.relation, triple.object);
        let metadata = Self::claim_metadata(id, None, &triple, Status::Suggested, &[], None, None);
        let seq = self.commit(JournalEvent::Record {
            id,
            decision: RecordDecision::Add,
            text,
            scope: "claims".into(),
            source: source_id,
            session: today(),
            metadata,
            access: self.access_for("claims"),
        })?;
        let mut out = json!({
            "claim_id": id, "status": Status::Suggested.name(), "existing": false,
            "durable": self.durable(), "seq": seq,
            "store_path": self.store_path_for_reply(), "store_kind": "kvlog",
        });
        if ignored_status {
            out["status_ignored"] =
                json!("a caller-supplied `status` is ignored; claims are created `suggested`");
        }
        Ok(out)
    }

    fn claim_evidence(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        let rid = args
            .get("claim_id")
            .and_then(Value::as_u64)
            .ok_or("`claim_id` is required")? as usize;
        let flag = |k: &str| args.get(k).and_then(Value::as_bool).unwrap_or(false);
        let kind = args
            .get("kind")
            .and_then(Value::as_str)
            .ok_or("`kind` is required")?;
        let ev = match kind {
            "source" => Evidence::Source {
                in_context: flag("in_context"),
            },
            "run" => Evidence::Run {
                baseline: flag("baseline"),
                controls: flag("controls"),
            },
            "replication" => Evidence::Replication,
            "contradiction" => Evidence::Contradiction,
            "agent" => Evidence::AgentConclusion,
            other => {
                return Err(format!(
                    "unknown evidence kind `{other}` (source, run, replication, contradiction, agent)"
                ));
            }
        };
        let note = args.get("note").and_then(Value::as_str);
        self.refresh_and_apply()?;
        let root = self
            .book
            .root_of(rid)
            .ok_or_else(|| format!("unknown claim id {rid}"))?;
        let c = self
            .book
            .get(root)
            .cloned()
            .ok_or_else(|| format!("unknown claim id {rid}"))?;
        if c.retracted {
            return Err(format!("claim {root} is retracted"));
        }
        let old = c.status();
        let mut log = c.log.clone();
        log.push(ev);
        let new = status_after(&log);
        debug_assert_eq!(new, iotadb::memory::claims::promote(old, ev));
        let id = self.next_id;
        let mut metadata =
            Self::claim_metadata(root, Some(c.current), &c.triple, new, &log, Some(ev), note);
        metadata.extend(c.publication_metadata());
        let seq = self.commit(JournalEvent::Record {
            id,
            decision: RecordDecision::Supersede {
                supersedes: c.current,
            },
            text: format!(
                "{} {} {}",
                c.triple.subject, c.triple.relation, c.triple.object
            ),
            scope: "claims".into(),
            source: c.source_id.clone(),
            session: today(),
            metadata,
            access: self.access_for("claims"),
        })?;
        Ok(json!({
            "claim_id": root, "record_id": id, "supersedes": c.current,
            "evidence": ev.encode(), "old_status": old.name(), "new_status": new.name(),
            "changed": old != new, "durable": self.durable(), "seq": seq,
        }))
    }

    /// Approve the wording of a claim for publication: confidence, an optional ICD 203 likelihood, the recheck triggers and
    /// both approved wordings. The status does not move: this record repeats the evidence log of the one it supersedes.
    /// Every rule of `claims_published` is checked here, so an invalid approval is refused at write time.
    fn claim_publish(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        let rid = args
            .get("claim_id")
            .and_then(Value::as_u64)
            .ok_or("`claim_id` is required")? as usize;
        let text = |k: &str| args.get(k).and_then(Value::as_str).map(str::to_string);
        let wording = |k: &str| {
            args.get("approved_wording")
                .and_then(|w| w.get(k))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let triggers = match args.get("recheck_triggers") {
            Some(Value::Array(a)) => a
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect::<Vec<_>>()
                .join(";"),
            Some(Value::String(s)) => s.clone(),
            _ => String::new(),
        };
        if triggers.contains(';')
            && matches!(args.get("recheck_triggers"), Some(Value::Array(a)) if a.iter().filter_map(Value::as_str).any(|t| t.contains(';')))
        {
            return Err("a recheck trigger cannot contain `;`".into());
        }
        self.refresh_and_apply()?;
        let root = self
            .book
            .root_of(rid)
            .ok_or_else(|| format!("unknown claim id {rid}"))?;
        let c = self
            .book
            .get(root)
            .cloned()
            .ok_or_else(|| format!("unknown claim id {rid}"))?;
        if c.retracted {
            return Err(format!("claim {root} is retracted"));
        }
        let mut metadata = Self::claim_metadata(
            root,
            Some(c.current),
            &c.triple,
            c.status(),
            &c.log,
            None,
            None,
        );
        for (key, val) in [
            (pkeys::CONFIDENCE, text("confidence")),
            (pkeys::LIKELIHOOD, text("likelihood")),
            (pkeys::RECHECK_TRIGGERS, Some(triggers)),
            (pkeys::WORDING_TECHNICAL, wording("technical")),
            (pkeys::WORDING_PUBLIC, wording("public")),
            (pkeys::CONDITIONS, text("conditions")),
        ] {
            if let Some(v) = val.filter(|v| !v.trim().is_empty()) {
                metadata.push((key.to_string(), v));
            }
        }
        match published_from_metadata(&metadata) {
            Ok(Some(_)) => {}
            Ok(None) => {
                return Err(
                    "nothing to publish: give confidence, recheck_triggers and approved_wording"
                        .into(),
                )
            }
            Err(e) => return Err(format!("not publishable: {e:?}")),
        }
        let id = self.next_id;
        let seq = self.commit(JournalEvent::Record {
            id,
            decision: RecordDecision::Supersede {
                supersedes: c.current,
            },
            text: format!(
                "{} {} {}",
                c.triple.subject, c.triple.relation, c.triple.object
            ),
            scope: "claims".into(),
            source: c.source_id.clone(),
            session: today(),
            metadata,
            access: self.access_for("claims"),
        })?;
        Ok(json!({
            "claim_id": root, "record_id": id, "supersedes": c.current, "status": c.status().name(),
            "published": true, "durable": self.durable(), "seq": seq,
        }))
    }

    /// Withdraw a claim from publication with a reason. The compiler refuses a withdrawn claim; evidence recorded
    /// afterwards keeps the withdrawal until the claim is published again.
    fn claim_withdraw(&mut self, args: &Value) -> Result<Value, String> {
        Self::refuse_claim_keys(args)?;
        let rid = args
            .get("claim_id")
            .and_then(Value::as_u64)
            .ok_or("`claim_id` is required")? as usize;
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .ok_or("`reason` is required and cannot be blank")?;
        self.refresh_and_apply()?;
        let root = self
            .book
            .root_of(rid)
            .ok_or_else(|| format!("unknown claim id {rid}"))?;
        let c = self
            .book
            .get(root)
            .cloned()
            .ok_or_else(|| format!("unknown claim id {rid}"))?;
        if c.retracted {
            return Err(format!("claim {root} is retracted"));
        }
        let mut metadata = Self::claim_metadata(
            root,
            Some(c.current),
            &c.triple,
            c.status(),
            &c.log,
            None,
            None,
        );
        metadata.extend(
            c.publication_metadata()
                .into_iter()
                .filter(|(k, _)| k != pkeys::WITHDRAWN),
        );
        metadata.push((pkeys::WITHDRAWN.to_string(), reason.to_string()));
        let id = self.next_id;
        let seq = self.commit(JournalEvent::Record {
            id,
            decision: RecordDecision::Supersede {
                supersedes: c.current,
            },
            text: format!(
                "{} {} {}",
                c.triple.subject, c.triple.relation, c.triple.object
            ),
            scope: "claims".into(),
            source: c.source_id.clone(),
            session: today(),
            metadata,
            access: self.access_for("claims"),
        })?;
        Ok(json!({
            "claim_id": root, "record_id": id, "supersedes": c.current, "withdrawn": reason,
            "durable": self.durable(), "seq": seq,
        }))
    }

    fn claim_status(&mut self, args: &Value) -> Result<Value, String> {
        let rid = args
            .get("claim_id")
            .and_then(Value::as_u64)
            .ok_or("`claim_id` is required")? as usize;
        self.refresh_and_apply()?;
        let root = self
            .book
            .root_of(rid)
            .ok_or_else(|| format!("unknown claim id {rid}"))?;
        let c = self
            .book
            .get(root)
            .cloned()
            .ok_or_else(|| format!("unknown claim id {rid}"))?;
        let mut s = Status::Suggested;
        let mut history = Vec::new();
        for (i, e) in c.log.iter().enumerate() {
            let before = s;
            s = iotadb::memory::claims::promote(s, *e);
            history.push(json!({
                "step": i + 1, "evidence": e.encode(), "before": before.name(), "after": s.name(),
                "record_id": c.chain.get(i + 1),
            }));
        }
        Ok(json!({
            "claim_id": root, "current_record_id": c.current, "records": c.chain,
            "subject": c.triple.subject, "relation": c.triple.relation, "object": c.triple.object,
            "valid_time": c.triple.time, "source_id": c.source_id,
            "status": c.status().name(), "retracted": c.retracted, "history": history,
        }))
    }

    fn claim_predict(&mut self, args: &Value) -> Result<Value, String> {
        let text_arg = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| format!("`{k}` is required"))
        };
        let subject = text_arg("subject")?;
        let relation = text_arg("relation")?;
        let k = args
            .get("k")
            .and_then(Value::as_u64)
            .unwrap_or(5)
            .clamp(1, 50) as usize;
        let min = match args.get("min_status").and_then(Value::as_str) {
            Some(s) => Status::parse(s).ok_or_else(|| format!("unknown status `{s}`"))?,
            None => Status::Suggested,
        };
        self.refresh_and_apply()?;
        let rows: Vec<(usize, ClaimState)> = self
            .book
            .iter()
            .map(|(root, c)| (root, c.clone()))
            .collect();
        let mut idx = LinkIndex::new();
        let mut n = 0usize;
        for (_, c) in &rows {
            if !c.retracted && c.status() >= min {
                idx.fold(&c.triple);
                n += 1;
            }
        }
        let describe = |objs: Vec<String>| -> Vec<Value> {
            objs.into_iter()
                .map(|o| {
                    let existing = self
                        .book
                        .by_triple(&Triple {
                            subject: subject.to_string(),
                            relation: relation.to_string(),
                            object: o.clone(),
                            time: 0,
                        })
                        .map(|(r, c)| (r, c.status()));
                    json!({
                        "object": o,
                        "existing_claim": existing.map(|(r, _)| r),
                        "existing_status": existing.map(|(_, s)| s.name()),
                    })
                })
                .collect()
        };
        Ok(json!({
            "subject": subject, "relation": relation, "k": k, "min_status": min.name(),
            "n_triples": n,
            "predictions": describe(idx.predict(subject, relation, k)),
            "relation_only_baseline": describe(idx.predict_relation_only(relation, k)),
            "note": "frequency counts over the stored claims, not evidence: a predicted object is not a claim until it is added and evidenced",
        }))
    }

    fn store_path_for_reply(&self) -> String {
        match &self.journal {
            Some(j) => j.aof_path().to_string_lossy().into_owned(),
            None => "<ephemeral>".into(),
        }
    }
}

/// Read the last `max_bytes` of a file, as text. Returns `(text, truncated)`.
///
/// Reading from the END keeps the read bounded, and the turns it returns are the most recent
/// ones — which is what a "what did we just decide" question is about. The cut can land
/// mid-record, so the first partial line is dropped.
fn read_tail(path: &Path, max_bytes: usize) -> Option<(String, bool)> {
    use std::io::{Read, Seek, SeekFrom};
    let file = fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let (start, truncated) = if len > max_bytes as u64 {
        (len - max_bytes as u64, true)
    } else {
        (0, false)
    };
    let mut file = file;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut buf).ok()?;
    if truncated {
        if let Some(idx) = buf.iter().position(|b| *b == b'\n') {
            buf.drain(..=idx);
        }
    }
    Some((String::from_utf8_lossy(&buf).into_owned(), truncated))
}

fn build_tree(text: &str, format: &str) -> DocTree {
    if format == "pdf_text" {
        DocTree::from_pdf_text(text)
    } else if format == "transcript" {
        transcript_tree(text)
    } else {
        DocTree::from_markdown(text)
    }
}

fn tools() -> Value {
    json!([
        {
            "name": "memory_record",
            "description": "Store a durable memory. Near-duplicates merge; later memories about the same subject supersede earlier ones. The reply says `durable: true` only after the journal line is fsynced; a failure is an error and nothing is stored.",
            "inputSchema": {"type": "object", "properties": {
                "text": {"type": "string", "description": "The memory, self-contained, one fact."},
                "scope": {"type": "string", "description": "Project or repo the memory belongs to."},
                "source": {"type": "string", "description": "Where it came from: commit, PR URL, Operately task id."},
                "metadata": {"type": "object", "description": "Optional string key/values. Keys starting with `claim.` are refused: use the claim tools."}
            }, "required": ["text"]}
        },
        {
            "name": "memory_recall",
            "description": "Recall memories relevant to a query (fused lexical, semantic, entity and recency ranking). Below the calibrated abstain threshold the reply is `abstained: true` with no memories: the store has nothing that answers the question.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string"},
                "scope": {"type": "string"},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50}
            }, "required": ["query"]}
        },
        {
            "name": "doc_index",
            "description": "Index a document as a PageIndex-style heading tree. The content is journaled; the path is provenance only. Re-indexing the same doc_id replaces the previous tree.",
            "inputSchema": {"type": "object", "properties": {
                "doc_id": {"type": "string"},
                "path": {"type": "string"},
                "text": {"type": "string"},
                "format": {"type": "string", "enum": ["markdown", "pdf_text", "transcript"]}
            }, "required": ["doc_id"]}
        },
        {
            "name": "session_search",
            "description": "Search the raw agent session transcripts (Claude Code, Codex, Pi) and return only the matching TURNS — never the whole file. This is the supported way to answer 'what did we decide about X': one indexer owns the raw session dirs, and only the matching turns come back.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string"},
                "provider": {"type": "string", "description": "claude | codex | pi; omit for all."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 200, "description": "How many transcripts to scan, newest first."},
                "max_hits": {"type": "integer", "minimum": 1, "maximum": 50},
                "max_bytes": {"type": "integer", "minimum": 65536, "maximum": 67108864, "description": "Bytes read per transcript, from the END (the most recent turns). Default 8 MiB."}
            }, "required": ["query"]}
        },
        {
            "name": "doc_search",
            "description": "PageIndex tree-walk retrieval over indexed documents: best sections with heading path, page and byte range and text.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string"},
                "doc_id": {"type": "string"},
                "beam": {"type": "integer", "minimum": 1, "maximum": 32},
                "max_hits": {"type": "integer", "minimum": 1, "maximum": 50}
            }, "required": ["query"]}
        },
        {
            "name": "memory_forget",
            "description": "Retract a memory by id. Ids are global across every session; an unknown or already retracted id is an error.",
            "inputSchema": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}
        },
        {
            "name": "claim_add",
            "description": "Add a claim (subject, relation, object, valid time). It is always created with status `suggested`; a status cannot be supplied. Adding the same triple again returns the existing claim.",
            "inputSchema": {"type": "object", "properties": {
                "subject": {"type": "string"}, "relation": {"type": "string"}, "object": {"type": "string"},
                "valid_time": {"type": "integer", "description": "When the assertion was true or published, e.g. a year or epoch day."},
                "source_id": {"type": "string"}
            }, "required": ["subject", "relation", "object", "valid_time"]}
        },
        {
            "name": "claim_evidence",
            "description": "Record one piece of evidence about a claim. The new status is computed by the promotion rule (one step at a time: suggested -> supported on an in-context source, supported -> tested on a run with baseline and controls, tested -> established on a replication; a contradiction lowers one step; an agent conclusion never moves it). A new superseding record is appended; history stays. Returns the old and new status.",
            "inputSchema": {"type": "object", "properties": {
                "claim_id": {"type": "integer"},
                "kind": {"type": "string", "enum": ["source", "run", "replication", "contradiction", "agent"]},
                "in_context": {"type": "boolean"}, "baseline": {"type": "boolean"}, "controls": {"type": "boolean"},
                "note": {"type": "string"}
            }, "required": ["claim_id", "kind"]}
        },
        {
            "name": "claim_publish",
            "description": "Approve a claim's wording for publication. Needs confidence (LOW|MODERATE|HIGH, a Webfold scale, not a probability), recheck_triggers (changes that invalidate the approval) and approved_wording.technical and .public; likelihood (one ICD 203 term) and conditions are optional. Every published-claim rule is checked at write time. The status does not move, and the paper compiler still renders the wording only when the status is tested or better.",
            "inputSchema": {"type": "object", "properties": {
                "claim_id": {"type": "integer"},
                "confidence": {"type": "string", "enum": ["LOW", "MODERATE", "HIGH"]},
                "likelihood": {"type": "string"},
                "recheck_triggers": {"type": "array", "items": {"type": "string"}},
                "approved_wording": {"type": "object", "properties": {"technical": {"type": "string"}, "public": {"type": "string"}}, "required": ["technical", "public"]},
                "conditions": {"type": "string"}
            }, "required": ["claim_id", "confidence", "recheck_triggers", "approved_wording"]}
        },
        {
            "name": "claim_withdraw",
            "description": "Withdraw a claim from publication, with a reason. The compiler refuses a withdrawn claim. Publishing again clears the withdrawal.",
            "inputSchema": {"type": "object", "properties": {"claim_id": {"type": "integer"}, "reason": {"type": "string"}}, "required": ["claim_id", "reason"]}
        },
        {
            "name": "claim_status",
            "description": "Current status of a claim and its evidence history (every step with the status before and after).",
            "inputSchema": {"type": "object", "properties": {"claim_id": {"type": "integer"}}, "required": ["claim_id"]}
        },
        {
            "name": "claim_predict",
            "description": "Top-k objects for (subject, relation) by frequency over the stored claims, plus the relation-only baseline. Counts, not evidence.",
            "inputSchema": {"type": "object", "properties": {
                "subject": {"type": "string"}, "relation": {"type": "string"},
                "k": {"type": "integer", "minimum": 1, "maximum": 50},
                "min_status": {"type": "string", "enum": ["suggested", "supported", "tested", "established"]}
            }, "required": ["subject", "relation"]}
        },
        {
            "name": "import_orphans",
            "description": "Fold the legacy JSONL store and the orphan kvlog memory stores into the canonical `<dir>/memoryfold.kvlog`. The memoryfold-named orphans under $HOME are found on their own; stores that earlier agents wrote under other names are imported when their paths are passed in `kvlog_paths` (or listed in MEMORYFOLD_LEGACY_KVLOG). Idempotent (a re-run adds zero events because the canonical store is the only writer). Never deletes or modifies the originals.",
            "inputSchema": {"type": "object", "properties": {
                "dry_run": {"type": "boolean", "description": "Print the plan and the counts without writing to the canonical store."},
                "kvlog_paths": {"type": "array", "items": {"type": "string"}, "description": "Kvlog memory stores to import in addition to the ones found under $HOME (for example stores an earlier agent wrote)."}
            }}
        }
    ])
}

fn handle(server: &mut Server, msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = id?; // notifications get no reply
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": msg.pointer("/params/protocolVersion").and_then(Value::as_str).unwrap_or(PROTOCOL),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "memoryfold", "version": env!("CARGO_PKG_VERSION")}
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": tools()})),
        "tools/call" => {
            let name = msg
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let args = msg
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(json!({}));
            let outcome = match name {
                "memory_record" => server.record(&args),
                "memory_recall" => server.recall(&args),
                "memory_forget" => server.forget(&args),
                "claim_add" => server.claim_add(&args),
                "claim_evidence" => server.claim_evidence(&args),
                "claim_publish" => server.claim_publish(&args),
                "claim_withdraw" => server.claim_withdraw(&args),
                "claim_status" => server.claim_status(&args),
                "claim_predict" => server.claim_predict(&args),
                "doc_index" => server.doc_index(&args),
                "doc_search" => server.doc_search(&args),
                "session_search" => server.session_search(&args),
                "import_orphans" => import_orphans(server, &args),
                other => Err(format!("unknown tool `{other}`")),
            };
            Ok(match outcome {
                Ok(value) => {
                    json!({"content": [{"type": "text", "text": value.to_string()}], "structuredContent": value})
                }
                Err(e) => json!({"content": [{"type": "text", "text": e}], "isError": true}),
            })
        }
        other => Err(json!({"code": -32601, "message": format!("method not found: {other}")})),
    };
    Some(match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
    })
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().collect();
    if args.len() >= 2 && args[1] == "import-orphans" {
        // Standalone mode: run the importer and exit. Useful for ops + scripts.
        let dry_run = args.iter().any(|a| a == "--dry-run");
        let mut extra: Vec<PathBuf> = Vec::new();
        let mut it = args.iter().skip(2);
        while let Some(a) = it.next() {
            if a == "--kvlog" {
                if let Some(p) = it.next() {
                    extra.push(PathBuf::from(p));
                }
            }
        }
        return match run_import_orphans(dry_run, &extra) {
            Ok(report) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).unwrap_or_default()
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("memoryfold-mcp import-orphans: {e}");
                ExitCode::from(2)
            }
        };
    }

    let dir = store_dir();
    let ephemeral = env::var("MEMORYFOLD_EPHEMERAL").is_ok_and(|v| v == "1");
    let mut server = match Server::open(&dir) {
        Ok(s) => s,
        Err(e) if ephemeral => {
            eprintln!(
                "memoryfold-mcp: EPHEMERAL MODE, nothing will be saved ({e}); set MEMORYFOLD_STORE or fix the path to run durably"
            );
            Server::ephemeral()
        }
        Err(e) => {
            eprintln!(
                "memoryfold-mcp: refusing to start without a durable store: {e}\n  \
                 fix the path or permissions (MEMORYFOLD_STORE={}), or set MEMORYFOLD_EPHEMERAL=1 to run knowingly without persistence",
                dir.display()
            );
            return ExitCode::from(2);
        }
    };
    eprintln!(
        "memoryfold-mcp: store={} (kvlog, {} events loaded)",
        server.store_path_for_reply(),
        server.store.len()
    );
    // The abstain threshold is a constructor argument with the calibrated default;
    // `MEMORYFOLD_ABSTAIN_THRESHOLD=off` restores the pre-abstention reply and a
    // number overrides the calibration for a controlled run.
    server = match env::var("MEMORYFOLD_ABSTAIN_THRESHOLD").ok().as_deref() {
        None => server,
        Some("off") | Some("none") => server.with_abstain_threshold(None),
        Some(value) => match value.trim().parse::<f32>() {
            Ok(threshold) => server.with_abstain_threshold(Some(threshold)),
            Err(_) => {
                eprintln!(
                    "memoryfold-mcp: MEMORYFOLD_ABSTAIN_THRESHOLD={value:?} is not `off` or a number"
                );
                return ExitCode::from(2);
            }
        },
    };
    eprintln!(
        "memoryfold-mcp: abstain_threshold={:?}",
        server.abstain_threshold
    );
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&mut server, &msg),
            Err(e) => Some(
                json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": e.to_string()}}),
            ),
        };
        if let Some(reply) = reply {
            let _ = writeln!(stdout, "{reply}");
            let _ = stdout.flush();
        }
    }
    ExitCode::SUCCESS
}

/// Discover and ingest every orphan store that A7 names, plus the kvlog stores the caller
/// passes explicitly. The canonical store is the ONLY writer; we never delete or modify the
/// originals. Idempotent: a re-run adds zero events because the canonical store is the single sink.
fn run_import_orphans(dry_run: bool, extra_kvlog: &[PathBuf]) -> Result<Value, String> {
    let dir = store_dir();
    let sources = discover_orphan_stores(&dir, extra_kvlog);
    let mut report = json!({
        "dry_run": dry_run,
        "canonical_store": dir.join(format!("{KVLOG_COLL}.kvlog")).to_string_lossy(),
        "sources": [],
    });
    let arr = report["sources"].as_array_mut().unwrap();
    for src in sources {
        let entry = match src {
            OrphanSource::Jsonl(path) => {
                let mut importer = JsonlJournal::open(&path)?;
                let in_count = importer.replay()?.len();
                if dry_run {
                    json!({"kind": "jsonl", "path": path.to_string_lossy(), "in_count": in_count, "out_count": 0, "status": "dry-run"})
                } else {
                    // The dry_run path returns early; here we open the canonical store and ingest.
                    let mut target = KvlogJournal::open(&dir, KVLOG_COLL)?;
                    let r = importer.ingest_into(&mut target)?;
                    json!({
                        "kind": "jsonl",
                        "path": r.origin.to_string_lossy(),
                        "in_count": r.in_count,
                        "out_count": r.out_count,
                        "warnings": r.warnings,
                        "status": "ingested",
                    })
                }
            }
            OrphanSource::KvlogLegacy(path) => {
                // The legacy kvlog stores are hex-encoded msgpack maps
                // (the `rel.kvlog` mention index is a different schema and is skipped).
                match iotadb::memory::journal::LegacyKvlogJournal::probe(&path) {
                    iotadb::memory::journal::LegacyKind::Records => {
                        if dry_run {
                            let importer =
                                iotadb::memory::journal::LegacyKvlogJournal::open(&path)?;
                            json!({
                                "kind": "kvlog-legacy",
                                "path": path.to_string_lossy(),
                                "in_count": importer.len(),
                                "gold_records": importer.gold_records,
                                "skipped_lines": importer.skipped_lines,
                                "out_count": 0,
                                "status": "dry-run",
                            })
                        } else {
                            let importer =
                                iotadb::memory::journal::LegacyKvlogJournal::open(&path)?;
                            let gold = importer.gold_records;
                            let skipped = importer.skipped_lines;
                            let mut target = KvlogJournal::open(&dir, KVLOG_COLL)?;
                            let r = importer.ingest_into(&mut target)?;
                            json!({
                                "kind": "kvlog-legacy",
                                "path": r.origin.to_string_lossy(),
                                "in_count": r.in_count,
                                "out_count": r.out_count,
                                "gold_records": gold,
                                "skipped_lines": skipped,
                                "warnings": r.warnings,
                                "status": "ingested",
                            })
                        }
                    }
                    iotadb::memory::journal::LegacyKind::RelationIndex => {
                        json!({
                            "kind": "kvlog-legacy",
                            "path": path.to_string_lossy(),
                            "status": "skipped",
                            "reason": "relation index (memory:rec:N#mentions); re-derivable from the records it indexes, not imported",
                        })
                    }
                    iotadb::memory::journal::LegacyKind::Unknown => {
                        json!({
                            "kind": "kvlog-legacy",
                            "path": path.to_string_lossy(),
                            "status": "skipped",
                            "reason": "unrecognised legacy kvlog schema",
                        })
                    }
                }
            }
        };
        arr.push(entry);
    }
    Ok(report)
}

#[derive(Debug)]
enum OrphanSource {
    Jsonl(PathBuf),
    KvlogLegacy(PathBuf),
}

/// A7's fragmentation list (the memoryfold-named stores under `$HOME`), plus every kvlog store
/// the caller names: `kvlog_paths` / `--kvlog` on the call, or the `MEMORYFOLD_LEGACY_KVLOG`
/// path list (the platform's path-list separator, as for `PATH`) for stores an earlier agent
/// wrote under another name. The current canonical store is skipped. Re-scans on every
/// invocation — cheap (a few `exists` checks) and matches the idempotent model.
fn discover_orphan_stores(canonical_dir: &Path, extra_kvlog: &[PathBuf]) -> Vec<OrphanSource> {
    let canonical = canonical_dir.join(format!("{KVLOG_COLL}.kvlog"));
    let mut out = Vec::new();
    let home = env::var("HOME").unwrap_or_default();
    let mut candidates: Vec<PathBuf> = vec![
        PathBuf::from(&home).join(".local/share/memoryfold/store.jsonl"),
        PathBuf::from(&home).join(".memoryfold/memory.kvlog"),
        PathBuf::from(&home).join(".memoryfold/rel.kvlog"),
    ];
    candidates.extend(extra_kvlog.iter().cloned());
    if let Ok(list) = env::var("MEMORYFOLD_LEGACY_KVLOG") {
        candidates.extend(env::split_paths(&list));
    }
    for p in candidates {
        if !p.exists() {
            continue;
        }
        if p.canonicalize().ok() == canonical.canonicalize().ok() {
            continue;
        }
        if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            out.push(OrphanSource::Jsonl(p));
        } else {
            out.push(OrphanSource::KvlogLegacy(p));
        }
    }
    out
}

fn import_orphans(server: &mut Server, args: &Value) -> Result<Value, String> {
    let dry_run = args
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if server.journal.is_none() {
        return Err(
            "import_orphans requires a durable store (start without MEMORYFOLD_EPHEMERAL=1)".into(),
        );
    }
    let kvlog_paths: Vec<PathBuf> = args
        .get("kvlog_paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    let report = run_import_orphans(dry_run, &kvlog_paths)?;
    Ok(report)
}

// ───────────────────────────────────────────────────────────────────────────────
// Tests — see TEST-PLAN.md for the control matrix (BASELINE GREEN → MUTANT RED →
// RESTORE GREEN). Each test in this file is a control: the OLD build's behaviour
// fails the gate; the named mutation is what makes it fail.
// ───────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn call(server: &mut Server, name: &str, args: Value) -> Value {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}});
        handle(server, &msg).unwrap()["result"]["structuredContent"].clone()
    }

    fn is_error(server: &mut Server, name: &str, args: Value) -> bool {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}});
        handle(server, &msg).unwrap()["result"]["isError"] == true
    }

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("mcp-test-stores");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        let p = dir.join(format!("{name}-{pid}"));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    // C2 control: a writable dir is required and a failure to open is a tool error.
    #[test]
    fn a_read_only_dir_refuses_to_start_instead_of_silently_keeping_memory_only() {
        let dir = scratch_dir("ro");
        // Wedge the dir read-only.
        let mut perms = fs::metadata(&dir).unwrap().permissions();
        #[cfg(unix)]
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o555);
        fs::set_permissions(&dir, perms.clone()).unwrap();
        if Server::open(&dir).is_ok() {
            // root can bypass chmod; restore and skip.
            let mut p = fs::metadata(&dir).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut p, 0o755);
            fs::set_permissions(&dir, p).unwrap();
            return;
        }
        let err = Server::open(&dir).err().expect("must refuse to start");
        assert!(
            err.contains("cannot create store dir") || err.contains("cannot open journal"),
            "{err}"
        );
        let mut p = fs::metadata(&dir).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut p, 0o755);
        fs::set_permissions(&dir, p).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    // C1 control: a recorded memory survives a restart and forget(id) retracts exactly it.
    #[test]
    fn a_recorded_memory_survives_a_restart_and_forget_persists() {
        let dir = scratch_dir("survive");
        {
            let mut s = Server::open(&dir).unwrap();
            let a = call(
                &mut s,
                "memory_record",
                json!({"text": "intent fleet supervise refills capacity without a lead turn"}),
            );
            assert_eq!(a["durable"], true);
            let _b = call(
                &mut s,
                "memory_record",
                json!({"text": "the Pi gate Override modal hung unattended agents"}),
            );
            let f = call(&mut s, "memory_forget", json!({"id": 1}));
            assert_eq!(f["retracted"], true);
        }
        let mut s = Server::open(&dir).unwrap();
        let hits = s
            .recall(&json!({"query": "fleet supervise refills"}))
            .unwrap();
        assert!(hits["memories"][0]["text"]
            .as_str()
            .unwrap()
            .contains("supervise"));
        let gone = s
            .recall(&json!({"query": "Pi gate Override modal"}))
            .unwrap();
        assert!(gone["memories"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["id"] != 1));
        let _ = fs::remove_dir_all(&dir);
    }

    // Protocol surface still works.
    #[test]
    fn protocol_initialize_and_list() {
        let dir = scratch_dir("proto");
        let mut s = Server::open(&dir).unwrap();
        let init = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "memoryfold");
        let list = handle(
            &mut s,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
        )
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        // Six memory tools, six claim tools (claim_predict is the thirteenth tool overall) and
        // import_orphans.
        assert_eq!(tools.len(), 13, "{tools:?}");
        for name in [
            "memory_record",
            "memory_recall",
            "doc_index",
            "session_search",
            "doc_search",
            "memory_forget",
            "claim_add",
            "claim_evidence",
            "claim_publish",
            "claim_withdraw",
            "claim_status",
            "claim_predict",
            "import_orphans",
        ] {
            assert!(
                tools.iter().any(|t| t["name"] == name),
                "tools/list is missing {name}"
            );
        }
        let _ = fs::remove_dir_all(&dir);
        let _ = s.warnings;
    }

    // Doc tree still works and replies carry the new fields.
    #[test]
    fn doc_index_then_search_returns_the_right_section_with_its_heading_path() {
        let dir = scratch_dir("doc");
        let mut s = Server::open(&dir).unwrap();
        let doc = "# Billing\n\n## OpenMeter\n\nUsage events are CloudEvents with an idempotency key.\n\n## Meteroid\n\nThe old backend, now offline.\n\n# Provisioning\n\n## API keys\n\nKeys are shown once and stored hashed.\n";
        let r = call(&mut s, "doc_index", json!({"doc_id": "ops", "text": doc}));
        assert!(r["nodes"].as_u64().unwrap() >= 5);
        assert_eq!(r["durable"], true);
        assert!(r["store_path"]
            .as_str()
            .unwrap()
            .contains("memoryfold.kvlog"));
        let hits = call(
            &mut s,
            "doc_search",
            json!({"query": "how are api keys stored", "max_hits": 3}),
        );
        let top = &hits["hits"][0];
        let title = top["title"].as_str().unwrap();
        assert!(
            title == "API keys" || title == "Provisioning",
            "top hit was {title}"
        );
        assert!(top["text"].as_str().unwrap().contains("hashed"));
        let billing = call(
            &mut s,
            "doc_search",
            json!({"query": "idempotency key for usage events", "max_hits": 1}),
        );
        let billing_title = billing["hits"][0]["title"].as_str().unwrap();
        assert!(
            billing_title == "OpenMeter" || billing_title == "Billing",
            "top hit was {billing_title}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // Error paths.
    #[test]
    fn empty_text_and_unknown_tool_are_errors() {
        let dir = scratch_dir("err");
        let mut s = Server::open(&dir).unwrap();
        let r = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "memory_record", "arguments": {"text": "  "}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        let u = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "nope", "arguments": {}}})).unwrap();
        assert_eq!(u["result"]["isError"], true);
        let _ = fs::remove_dir_all(&dir);
    }

    // C3 control: two processes get distinct global ids under the lock, and forget(id)
    // retracts exactly the right record even after a second process wrote later events.
    #[test]
    fn two_sessions_share_one_id_space_and_forget_hits_the_named_record() {
        let dir = scratch_dir("twosessions");
        let mut two = Server::open(&dir).unwrap();
        let a = call(
            &mut two,
            "memory_record",
            json!({"text": "A recorded by session two", "scope": "t"}),
        );
        let b = call(
            &mut two,
            "memory_record",
            json!({"text": "B recorded by session two", "scope": "t"}),
        );
        assert_eq!((a["id"].as_u64(), b["id"].as_u64()), (Some(0), Some(1)));
        drop(two);
        let mut one = Server::open(&dir).unwrap();
        let c = call(
            &mut one,
            "memory_record",
            json!({"text": "C recorded by session one", "scope": "t"}),
        );
        assert_eq!(
            c["id"].as_u64(),
            Some(2),
            "ids must be global across sessions"
        );
        let f = call(&mut one, "memory_forget", json!({"id": 2}));
        assert_eq!(f["retracted"], true);
        // A fresh replay sees A and B (C was forgotten).
        let mut fresh = Server::open(&dir).unwrap();
        let texts: Vec<String> = fresh
            .recall(&json!({"query": "recorded by session", "limit": 10}))
            .unwrap()["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect();
        assert!(
            texts.iter().any(|t| t.starts_with("A recorded")),
            "A must survive: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.starts_with("B recorded")),
            "B must survive: {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.starts_with("C recorded")),
            "C was forgotten: {texts:?}"
        );
        // Double forget / unknown id is an error.
        assert!(
            is_error(&mut one, "memory_forget", json!({"id": 2})),
            "double forget is an error"
        );
        assert!(
            is_error(&mut one, "memory_forget", json!({"id": 99})),
            "unknown id is an error"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // C4 control: a doc that was indexed with text survives its source file being deleted,
    // because the content is journaled. The OLD build re-read the path on every start.
    #[test]
    fn an_indexed_document_survives_its_source_file_being_deleted() {
        let dir = scratch_dir("docs");
        let src = dir.join("plan.md");
        fs::write(
            &src,
            "# Plan\n\n## Rollback\n\nRestore the previous generation by manifest.\n",
        )
        .unwrap();
        {
            let mut s = Server::open(&dir).unwrap();
            let r = call(
                &mut s,
                "doc_index",
                json!({"doc_id": "plan", "path": src.to_str().unwrap()}),
            );
            assert_eq!(r["durable"], true);
        }
        fs::remove_file(&src).unwrap();
        let mut s = Server::open(&dir).unwrap();
        let hits = call(
            &mut s,
            "doc_search",
            json!({"query": "restore previous generation"}),
        );
        assert!(
            !hits["hits"].as_array().unwrap().is_empty(),
            "document must still be searchable"
        );
        assert!(
            hits["warnings"].is_null(),
            "no warning for a v3 document with text: {hits}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // C5 control: a legacy JSONL store ingests losslessly. Idempotent: a second run
    // adds zero events because the canonical store is the only writer.
    #[test]
    fn an_orphan_jsonl_store_is_ingested_losslessly_and_idempotently() {
        let dir = scratch_dir("ingest");
        // Create a legacy JSONL store at a known location.
        let jsonl = dir.join("legacy.jsonl");
        fs::write(&jsonl, concat!(
            "{\"op\":\"record\",\"scope\":\"billing\",\"session\":20731,\"source\":null,\"text\":\"Billing backend is OpenMeter\"}\n",
            "{\"op\":\"record\",\"scope\":\"intent\",\"session\":20731,\"source\":null,\"text\":\"intent main stopped compiling\"}\n",
            "{\"op\":\"record\",\"scope\":\"intent\",\"session\":20731,\"source\":null,\"text\":\"the Pi gate Override modal hung unattended agents\"}\n",
            "{\"op\":\"forget\",\"id\":1}\n",
        )).unwrap();
        // First the import needs a canonical store; seed it with one event so it exists.
        let mut s = Server::open(&dir).unwrap();
        call(&mut s, "memory_record", json!({"text": "seed"}));
        // Now point the importer at the JSONL we just wrote by setting it as
        // MEMORYFOLD_STORE-or-canonical. The importer discovers it via A7's path list,
        // and we want it to ingest from this specific path. For the unit test, we
        // call the JSONL importer directly through the journal API.
        let importer = iotadb::memory::journal::JsonlJournal::open(&jsonl).unwrap();
        let mut target = iotadb::memory::journal::KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
        let report = importer.ingest_into(&mut target).unwrap();
        assert_eq!(report.in_count, 4);
        assert_eq!(report.out_count, 4);
        // The events now live in the canonical store; a SECOND ingest of the same
        // source must add exactly zero events (idempotency is measured, not asserted).
        let events = target.replay().unwrap();
        assert_eq!(events.len(), 5, "1 seed + 4 imported");
        // The legacy forget {id: 1} must retract the SECOND imported record
        // ("intent main stopped compiling", canonical id 2) — not the seed at id 1:
        // forgets are re-addressed to the canonical id the journal allocated for the
        // legacy position. Proof through the server's own reader: the forgotten text
        // no longer recalls, the sibling record still does.
        let mut s2 = Server::open(&dir).unwrap().with_abstain_threshold(None);
        let forgotten = call(
            &mut s2,
            "memory_recall",
            json!({"query": "stopped compiling"}),
        );
        let forgotten_hits = forgotten["memories"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(
            !forgotten_hits.iter().any(|m| m["text"]
                .as_str()
                .unwrap_or("")
                .contains("stopped compiling")),
            "the forget must retract the second imported record: {forgotten_hits:?}"
        );
        assert!(
            forgotten_hits
                .iter()
                .any(|m| m["text"].as_str().unwrap_or("") == "seed"),
            "the seed at canonical id 1 must survive: {forgotten_hits:?}"
        );
        let sibling = call(
            &mut s2,
            "memory_recall",
            json!({"query": "Override modal hung unattended agents"}),
        );
        let sibling_hits = sibling["memories"].as_array().cloned().unwrap_or_default();
        assert!(
            sibling_hits
                .iter()
                .any(|m| m["text"].as_str().unwrap_or("").contains("Override modal")),
            "the sibling imported record must still recall: {sibling_hits:?}"
        );
        // Second ingest: zero new events.
        let importer2 = iotadb::memory::journal::JsonlJournal::open(&jsonl).unwrap();
        let report2 = importer2.ingest_into(&mut target).unwrap();
        assert_eq!(report2.in_count, 4);
        assert_eq!(
            report2.out_count, 0,
            "a re-run of the same import adds zero events"
        );
        let events_after = target.replay().unwrap();
        assert_eq!(
            events_after.len(),
            5,
            "store unchanged after the idempotent re-run"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    // The canonical store path: MEMORYFOLD_STORE wins over XDG and HOME; empty values
    // fall through. Pure-function tests (no env mutation in the test process).
    #[test]
    fn store_dir_precedence_obeys_the_env_contract() {
        assert_eq!(
            store_dir_from(
                Some("/custom/store".into()),
                Some("/xdg".into()),
                Some("/home".into())
            ),
            PathBuf::from("/custom/store"),
            "MEMORYFOLD_STORE overrides everything"
        );
        assert_eq!(
            store_dir_from(None, Some("/xdg".into()), Some("/home".into())),
            PathBuf::from("/xdg/memoryfold"),
            "XDG_DATA_HOME/memoryfold without the override"
        );
        assert_eq!(
            store_dir_from(None, None, Some("/home".into())),
            PathBuf::from("/home/.local/share/memoryfold"),
            "HOME fallback is the historic default"
        );
        assert_eq!(
            store_dir_from(Some(String::new()), None, Some("/home".into())),
            PathBuf::from("/home/.local/share/memoryfold"),
            "an EMPTY MEMORYFOLD_STORE is not a path; fall through"
        );
        assert_eq!(
            store_dir_from(None, None, None),
            PathBuf::from("./.local/share/memoryfold"),
            "no env at all: relative fallback, never a panic"
        );
    }

    // ---- claim ledger: the promotion rule cannot be bypassed through the server ----

    fn add_claim(s: &mut Server, subj: &str, rel: &str, obj: &str, t: u64) -> u64 {
        let r = call(
            s,
            "claim_add",
            json!({"subject": subj, "relation": rel, "object": obj, "valid_time": t}),
        );
        r["claim_id"]
            .as_u64()
            .unwrap_or_else(|| panic!("claim_add failed: {r}"))
    }

    fn evidence(s: &mut Server, id: u64, args: Value) -> Value {
        let mut a = args;
        a["claim_id"] = json!(id);
        call(s, "claim_evidence", a)
    }

    fn tested_claim(s: &mut Server) -> u64 {
        let r = call(
            s,
            "claim_add",
            json!({"subject": "A", "relation": "beats", "object": "B", "valid_time": 2026}),
        );
        let id = r["claim_id"].as_u64().unwrap();
        evidence(s, id, json!({"kind": "source", "in_context": true}));
        evidence(
            s,
            id,
            json!({"kind": "run", "baseline": true, "controls": true, "note": "results/run-7.json"}),
        );
        id
    }

    fn publish_args(id: u64) -> Value {
        json!({
            "claim_id": id, "confidence": "MODERATE",
            "recheck_triggers": ["harness revision changes", "new hardware"],
            "approved_wording": {"technical": "A beat B on the held-out set by 3.1 points.", "public": "A did better than B in our test."}
        })
    }

    #[test]
    fn publishing_writes_the_approval_without_moving_the_status_and_invalid_approvals_are_refused()
    {
        let dir = scratch_dir("claim-publish");
        let mut s = Server::open(&dir).unwrap();
        let id = tested_claim(&mut s);
        // refused: no triggers, no wording, bad confidence, a status smuggled in
        for bad in [
            json!({"claim_id": id, "confidence": "MODERATE", "approved_wording": {"technical": "x.", "public": "y."}}),
            json!({"claim_id": id, "confidence": "MODERATE", "recheck_triggers": ["t"]}),
            json!({"claim_id": id, "confidence": "CERTAIN", "recheck_triggers": ["t"], "approved_wording": {"technical": "x.", "public": "y."}}),
            json!({"claim_id": id, "confidence": "HIGH", "recheck_triggers": ["t"], "approved_wording": {"technical": "x.", "public": "y."}, "claim.status": "established"}),
            json!({"claim_id": 999, "confidence": "HIGH", "recheck_triggers": ["t"], "approved_wording": {"technical": "x.", "public": "y."}}),
            // a confidence level and a likelihood in one sentence
            json!({"claim_id": id, "confidence": "HIGH", "recheck_triggers": ["t"], "approved_wording": {"technical": "We have high confidence this is very likely.", "public": "y."}}),
        ] {
            assert!(is_error(&mut s, "claim_publish", bad.clone()), "{bad}");
        }
        assert_eq!(
            call(&mut s, "claim_status", json!({"claim_id": id}))["status"],
            "tested",
            "refusals wrote nothing"
        );
        let r = call(&mut s, "claim_publish", publish_args(id));
        assert_eq!(
            (r["published"].clone(), r["status"].clone()),
            (json!(true), json!("tested")),
            "{r}"
        );
        let c = s.book.get(id as usize).unwrap();
        assert_eq!(c.status(), Status::Tested);
        assert_eq!(c.notes, vec!["results/run-7.json"]);
        let p = published_from_metadata(&c.metadata).unwrap().unwrap();
        assert_eq!(
            p.recheck_triggers,
            vec!["harness revision changes", "new hardware"]
        );
    }

    #[test]
    fn evidence_after_publishing_keeps_the_wording_and_a_withdrawal_persists_until_republished() {
        let dir = scratch_dir("claim-withdraw");
        let mut s = Server::open(&dir).unwrap();
        let id = tested_claim(&mut s);
        call(&mut s, "claim_publish", publish_args(id));
        // replication promotes to established and the approval rides along
        let e = evidence(&mut s, id, json!({"kind": "replication"}));
        assert_eq!(e["new_status"], "established");
        assert!(
            published_from_metadata(&s.book.get(id as usize).unwrap().metadata)
                .unwrap()
                .is_some()
        );
        // a withdrawal needs a reason
        assert!(is_error(&mut s, "claim_withdraw", json!({"claim_id": id})));
        assert!(is_error(
            &mut s,
            "claim_withdraw",
            json!({"claim_id": id, "reason": "   "})
        ));
        call(
            &mut s,
            "claim_withdraw",
            json!({"claim_id": id, "reason": "the baseline was mislabelled"}),
        );
        let md = s.book.get(id as usize).unwrap().metadata.clone();
        assert_eq!(
            iotadb::memory::claims_published::withdrawal_reason(&md),
            Some("the baseline was mislabelled")
        );
        assert!(
            published_from_metadata(&md).unwrap().is_some(),
            "the wording stays on record"
        );
        // more evidence does not lift it
        evidence(&mut s, id, json!({"kind": "contradiction"}));
        let md = s.book.get(id as usize).unwrap().metadata.clone();
        assert!(iotadb::memory::claims_published::is_withdrawal(&md));
        // publishing again does
        call(&mut s, "claim_publish", publish_args(id));
        assert!(!iotadb::memory::claims_published::is_withdrawal(
            &s.book.get(id as usize).unwrap().metadata
        ));
        // and all of it survives a restart: the state is the journal's
        drop(s);
        let s2 = Server::open(&dir).unwrap();
        let c = s2.book.get(id as usize).unwrap();
        assert!(published_from_metadata(&c.metadata).unwrap().is_some());
    }

    #[test]
    fn claims_start_suggested_whatever_the_caller_passes_and_climb_one_step_at_a_time() {
        let dir = scratch_dir("claim-ladder");
        let mut s = Server::open(&dir).unwrap();
        let r = call(
            &mut s,
            "claim_add",
            json!({
                "subject": "geneA", "relation": "regulates", "object": "geneB", "valid_time": 2019, "status": "established"
            }),
        );
        assert_eq!(r["status"], "suggested");
        assert!(r["status_ignored"].is_string(), "{r}");
        let id = r["claim_id"].as_u64().unwrap();
        // adding the same triple again returns the same claim and writes nothing
        let again = call(
            &mut s,
            "claim_add",
            json!({"subject": "geneA", "relation": "regulates", "object": "geneB", "valid_time": 2019}),
        );
        assert_eq!(again["claim_id"].as_u64(), Some(id));
        assert_eq!(again["existing"], true);
        // evidence out of order or too weak does nothing
        for weak in [
            json!({"kind": "replication"}),
            json!({"kind": "run", "baseline": true, "controls": true}),
            json!({"kind": "source", "in_context": false}),
            json!({"kind": "agent"}),
        ] {
            let e = evidence(&mut s, id, weak.clone());
            assert_eq!(
                (e["old_status"].as_str(), e["new_status"].as_str()),
                (Some("suggested"), Some("suggested")),
                "{weak} {e}"
            );
        }
        let e = evidence(&mut s, id, json!({"kind": "source", "in_context": true}));
        assert_eq!(
            (e["old_status"].as_str(), e["new_status"].as_str()),
            (Some("suggested"), Some("supported"))
        );
        let e = evidence(
            &mut s,
            id,
            json!({"kind": "run", "baseline": true, "controls": false}),
        );
        assert_eq!(e["new_status"], "supported");
        let e = evidence(
            &mut s,
            id,
            json!({"kind": "run", "baseline": true, "controls": true}),
        );
        assert_eq!(e["new_status"], "tested");
        let e = evidence(&mut s, id, json!({"kind": "replication"}));
        assert_eq!(e["new_status"], "established");
        let e = evidence(&mut s, id, json!({"kind": "contradiction"}));
        assert_eq!(
            (e["old_status"].as_str(), e["new_status"].as_str()),
            (Some("established"), Some("tested"))
        );
        let st = call(&mut s, "claim_status", json!({"claim_id": id}));
        assert_eq!(st["status"], "tested");
        assert_eq!(st["history"].as_array().unwrap().len(), 9);
        assert_eq!(
            st["records"].as_array().unwrap().len(),
            10,
            "one creation record plus one superseding record per evidence call"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_agents_conclusion_never_changes_status_through_the_server() {
        let dir = scratch_dir("claim-agent");
        let mut s = Server::open(&dir).unwrap();
        let id = add_claim(&mut s, "x", "causes", "y", 1);
        for _ in 0..3 {
            let e = evidence(&mut s, id, json!({"kind": "agent", "note": "I am sure"}));
            assert_eq!(e["old_status"], "suggested");
            assert_eq!(e["new_status"], "suggested");
            assert_eq!(e["changed"], false);
        }
        evidence(&mut s, id, json!({"kind": "source", "in_context": true}));
        for _ in 0..3 {
            let e = evidence(&mut s, id, json!({"kind": "agent"}));
            assert_eq!(
                (e["old_status"].as_str(), e["new_status"].as_str()),
                (Some("supported"), Some("supported"))
            );
        }
        assert_eq!(
            call(&mut s, "claim_status", json!({"claim_id": id}))["status"],
            "supported"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_status_cannot_be_set_directly_on_any_path() {
        let dir = scratch_dir("claim-refuse");
        let mut s = Server::open(&dir).unwrap();
        let before = s.store.len();
        // the generic add, as a top-level key and as metadata
        assert!(is_error(
            &mut s,
            "memory_record",
            json!({"text": "geneA regulates geneB", "claim.status": "established"})
        ));
        assert!(is_error(
            &mut s,
            "memory_record",
            json!({"text": "geneA regulates geneB", "metadata": {"claim.status": "established"}})
        ));
        assert!(is_error(
            &mut s,
            "memory_record",
            json!({"text": "t", "metadata": {"claim.subject": "a", "claim.relation": "r", "claim.object": "o", "claim.valid_time": "1", "claim.root": "0"}})
        ));
        // the claim tools
        assert!(is_error(
            &mut s,
            "claim_add",
            json!({"subject": "a", "relation": "r", "object": "o", "valid_time": 1, "claim.status": "established"})
        ));
        assert!(is_error(
            &mut s,
            "claim_add",
            json!({"subject": "a", "relation": "r", "object": "o", "valid_time": 1, "metadata": {"claim.status": "tested"}})
        ));
        let id = add_claim(&mut s, "a", "r", "o", 1);
        assert!(is_error(
            &mut s,
            "claim_evidence",
            json!({"claim_id": id, "kind": "agent", "claim.status": "established"})
        ));
        assert!(is_error(
            &mut s,
            "claim_evidence",
            json!({"claim_id": id, "kind": "established"})
        ));
        assert!(is_error(
            &mut s,
            "claim_evidence",
            json!({"claim_id": 999, "kind": "agent"})
        ));
        assert_eq!(
            s.store.len(),
            before + 1,
            "only the one legitimate claim_add wrote a record"
        );
        assert_eq!(
            call(&mut s, "claim_status", json!({"claim_id": id}))["status"],
            "suggested"
        );
        // a harmless generic add with ordinary metadata still works
        let ok = call(
            &mut s,
            "memory_record",
            json!({"text": "plain note about something else", "metadata": {"origin": "test"}}),
        );
        assert_eq!(ok["op"], "add");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_and_history_survive_a_restart_by_journal_replay() {
        let dir = scratch_dir("claim-restart");
        let (id, other);
        {
            let mut s = Server::open(&dir).unwrap();
            id = add_claim(&mut s, "geneA", "regulates", "geneB", 2019);
            other = add_claim(&mut s, "geneA", "regulates", "geneC", 2020);
            add_claim(&mut s, "geneD", "regulates", "geneB", 2021);
            evidence(&mut s, id, json!({"kind": "source", "in_context": true}));
            evidence(&mut s, id, json!({"kind": "agent"}));
            evidence(
                &mut s,
                id,
                json!({"kind": "run", "baseline": true, "controls": true}),
            );
        }
        let mut s = Server::open(&dir).unwrap();
        let st = call(&mut s, "claim_status", json!({"claim_id": id}));
        assert_eq!(st["status"], "tested", "{st}");
        assert_eq!(st["history"].as_array().unwrap().len(), 3);
        assert_eq!(st["history"][1]["evidence"], "agent");
        assert_eq!(st["history"][1]["after"], "supported");
        assert_eq!(
            call(&mut s, "claim_status", json!({"claim_id": other}))["status"],
            "suggested"
        );
        // evidence continues from the replayed state
        let e = evidence(&mut s, id, json!({"kind": "replication"}));
        assert_eq!(
            (e["old_status"].as_str(), e["new_status"].as_str()),
            (Some("tested"), Some("established"))
        );
        drop(s);
        let mut s = Server::open(&dir).unwrap();
        assert_eq!(
            call(&mut s, "claim_status", json!({"claim_id": id}))["status"],
            "established"
        );
        // a record id inside the chain addresses the same claim
        let st = call(&mut s, "claim_status", json!({"claim_id": id}));
        let mid = st["records"][2].as_u64().unwrap();
        assert_eq!(
            call(&mut s, "claim_status", json!({"claim_id": mid}))["claim_id"].as_u64(),
            Some(id)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A journal line that claims `established` with no evidence behind it (written by hand, or by a bad writer) does
    /// not create an established claim: the status is recomputed from the evidence log on replay.
    #[test]
    fn a_forged_status_in_the_journal_is_not_believed_on_replay() {
        let dir = scratch_dir("claim-forged");
        {
            let mut j = KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
            let md = |k: &str, v: &str| (k.to_string(), v.to_string());
            j.append(JournalEvent::Record {
                id: 0,
                decision: RecordDecision::Add,
                text: "a r o".into(),
                scope: "claims".into(),
                source: None,
                session: 1,
                metadata: vec![
                    md("claim.root", "0"),
                    md("claim.subject", "a"),
                    md("claim.relation", "r"),
                    md("claim.object", "o"),
                    md("claim.valid_time", "1"),
                    md("claim.status", "established"),
                ],
                access: Access::default(),
            })
            .unwrap();
            // a second forged record that supersedes it and claims three evidence entries at once
            j.append(JournalEvent::Record {
                id: 1,
                decision: RecordDecision::Supersede { supersedes: 0 },
                text: "a r o".into(),
                scope: "claims".into(),
                source: None,
                session: 1,
                metadata: vec![
                    md("claim.root", "0"),
                    md("claim.prev", "0"),
                    md("claim.subject", "a"),
                    md("claim.relation", "r"),
                    md("claim.object", "o"),
                    md("claim.valid_time", "1"),
                    md("claim.status", "established"),
                    md("claim.log", "source:1;run:11;replication"),
                ],
                access: Access::default(),
            })
            .unwrap();
        }
        let mut s = Server::open(&dir).unwrap();
        let st = call(&mut s, "claim_status", json!({"claim_id": 0}));
        assert_eq!(st["status"], "suggested", "{st}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn claim_predict_counts_stored_claims_and_reports_the_relation_only_baseline() {
        let dir = scratch_dir("claim-predict");
        let mut s = Server::open(&dir).unwrap();
        for (i, (sub, obj)) in [("a", "x"), ("a", "x"), ("b", "y"), ("c", "y"), ("d", "y")]
            .iter()
            .enumerate()
        {
            // distinct triples: vary the valid time is not enough (same triple dedups), so vary the relation target
            let o = obj.to_string();
            let sub = format!("{sub}{}", if i == 1 { "2" } else { "" });
            let _ = add_claim(&mut s, &sub, "links", &o, i as u64);
        }
        add_claim(&mut s, "a", "links", "z", 9);
        let p = call(
            &mut s,
            "claim_predict",
            json!({"subject": "a", "relation": "links", "k": 2}),
        );
        let objs: Vec<&str> = p["predictions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["object"].as_str().unwrap())
            .collect();
        assert!(objs.contains(&"x") && objs.contains(&"z"), "{p}");
        assert_eq!(p["relation_only_baseline"][0]["object"], "y", "{p}");
        assert_eq!(p["n_triples"], 6);
        // restricting to claims with evidence leaves nothing to count
        let p = call(
            &mut s,
            "claim_predict",
            json!({"subject": "a", "relation": "links", "min_status": "supported"}),
        );
        assert_eq!(p["n_triples"], 0);
        assert!(p["predictions"].as_array().unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/memory-abstain-577")
    }

    /// The committed fixture's corpus as one store: the same records in, the same
    /// ranking out, on every re-run. Sessions are flat, so no query's score can
    /// depend on the clock.
    fn fixture_server() -> Server {
        let fixture: Value =
            serde_json::from_str(&fs::read_to_string(fixture_dir().join("fixture.json")).unwrap())
                .unwrap();
        let records: Vec<MemoryRecord> = fixture["corpus"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, text)| MemoryRecord::from_text(i, 0, i, None, false, text.as_str().unwrap()))
            .collect();
        let mut server = Server::ephemeral();
        server.store = MemoryStore::from_records(records);
        for id in 0..server.store.len() {
            server.meta.insert(id, ("bench".to_string(), None, false));
        }
        server
    }

    // E2 (Orca item 577): the committed set and seed, the calibrated threshold as the
    // constructor default, both pre-registered reads, and the interval in the doc.
    #[test]
    fn the_committed_fixture_calibrates_the_abstain() {
        use iotadb::memory::abstain::{
            mean_interval95, quantile_interval95, threshold_for_precision,
            CALIBRATED_ABSTAIN_THRESHOLD, CALIBRATION_INTERVAL_95, CALIBRATION_SEED,
            KNOWN_RECALL_TOLERANCE, TARGET_ABSTAIN_PRECISION,
        };
        let dir = fixture_dir();
        let fixture: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("fixture.json")).unwrap()).unwrap();
        assert_eq!(fixture["seed"].as_u64(), Some(CALIBRATION_SEED));
        assert_eq!(fixture["known"].as_array().unwrap().len(), 200);
        assert_eq!(fixture["unknown"].as_array().unwrap().len(), 200);
        let committed: Vec<Value> = fs::read_to_string(dir.join("scores.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let calibration: Value =
            serde_json::from_str(&fs::read_to_string(dir.join("calibration.json")).unwrap())
                .unwrap();

        let mut shipped = fixture_server();
        let threshold = shipped
            .abstain_threshold
            .expect("the product default is the calibration");
        assert_eq!(threshold, CALIBRATED_ABSTAIN_THRESHOLD);
        assert_eq!(
            CALIBRATION_INTERVAL_95,
            (
                calibration["threshold_interval95"][0].as_f64().unwrap(),
                calibration["threshold_interval95"][1].as_f64().unwrap(),
            )
        );
        let mut ranked = fixture_server().with_abstain_threshold(None);

        let mut known_scores: Vec<f32> = Vec::new();
        let mut known_hit: Vec<bool> = Vec::new();
        let mut unknown_scores: Vec<f32> = Vec::new();
        for row in &committed {
            let query = row["query"].as_str().unwrap();
            // The ranking arm (no threshold) is what the committed scores record.
            let reply = call(
                &mut ranked,
                "memory_recall",
                json!({"query": query, "limit": 5}),
            );
            assert!(!reply.as_object().unwrap().contains_key("abstained"));
            let memories = reply["memories"].as_array().unwrap();
            let top = memories
                .first()
                .and_then(|m| m["score"].as_f64())
                .unwrap_or(0.0) as f32;
            let expected = row["top_score"].as_f64().unwrap() as f32;
            assert!(
                (top - expected).abs() <= 1e-6,
                "{query}: {top} != {expected}"
            );
            // The shipped arm makes the abstain decision on the same score.
            let decided = call(
                &mut shipped,
                "memory_recall",
                json!({"query": query, "limit": 5}),
            );
            assert_eq!(decided["abstained"], json!(top < threshold), "{query}");
            if decided["abstained"] == json!(true) {
                assert!(decided["memories"].as_array().unwrap().is_empty());
            }
            if row["kind"] == "known" {
                let evidence: Vec<usize> = row["evidence"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_u64().unwrap() as usize)
                    .collect();
                let hit = memories
                    .iter()
                    .any(|m| evidence.contains(&(m["id"].as_u64().unwrap() as usize)));
                assert_eq!(hit, row["hit_at_5"].as_bool().unwrap(), "{query}");
                known_scores.push(top);
                known_hit.push(hit);
            } else {
                unknown_scores.push(top);
            }
        }

        // Recompute every reported number from the per-query rows.
        let recomputed_threshold =
            threshold_for_precision(&unknown_scores, TARGET_ABSTAIN_PRECISION).unwrap();
        assert_eq!(recomputed_threshold, threshold);
        let n = known_scores.len();
        let baseline = known_hit.iter().filter(|hit| **hit).count() as f64 / n as f64;
        let unknown_flags: Vec<f64> = unknown_scores
            .iter()
            .map(|&score| f64::from(u8::from(score < threshold)))
            .collect();
        let precision = unknown_flags.iter().sum::<f64>() / unknown_flags.len() as f64;
        let answered: Vec<f64> = known_scores
            .iter()
            .zip(&known_hit)
            .map(|(&score, &hit)| f64::from(u8::from(score >= threshold && hit)))
            .collect();
        let recall = answered.iter().sum::<f64>() / n as f64;
        let close =
            |a: f64, b: Value| assert!((a - b.as_f64().unwrap()).abs() <= 1e-9, "{a} != {b}");
        close(precision, calibration["abstain_precision"].clone());
        close(recall, calibration["recall_at_5"].clone());
        close(baseline, calibration["baseline_recall_at_5"].clone());
        close(
            recomputed_threshold as f64,
            calibration["threshold"].clone(),
        );
        assert_eq!(
            mean_interval95(&unknown_flags),
            Some((
                calibration["abstain_precision_interval95"][0]
                    .as_f64()
                    .unwrap(),
                calibration["abstain_precision_interval95"][1]
                    .as_f64()
                    .unwrap(),
            ))
        );
        assert_eq!(
            quantile_interval95(&unknown_scores, TARGET_ABSTAIN_PRECISION),
            Some((
                CALIBRATION_INTERVAL_95.0 as f32,
                CALIBRATION_INTERVAL_95.1 as f32
            ))
        );

        // The pre-registered reads: met or honestly missed, recorded either way.
        assert!(
            precision >= TARGET_ABSTAIN_PRECISION,
            "abstain precision {precision}"
        );
        assert!(
            baseline - recall <= KNOWN_RECALL_TOLERANCE,
            "known recall {recall} vs baseline {baseline}"
        );
        assert_eq!(calibration["thresholds_met"], json!(true));
    }

    // The threshold is a constructor argument: `None` is exactly the old reply.
    #[test]
    fn the_abstain_threshold_is_a_constructor_argument_and_off_restores_the_old_reply() {
        let one_record = || {
            let mut server = Server::ephemeral();
            server.store = MemoryStore::from_records(vec![MemoryRecord::from_text(
                0,
                0,
                0,
                None,
                false,
                "auth p99 latency at 03:12 on edge-1 was 420 ms after the schema migration.",
            )]);
            server.meta.insert(0, ("bench".into(), None, false));
            server
        };
        let query = json!({"query": "How long should I proof the sourdough before it is ready?"});
        // A threshold above the score turns the same ranking into an abstention.
        let mut high = one_record().with_abstain_threshold(Some(1.0));
        let decided = call(&mut high, "memory_recall", query.clone());
        assert_eq!(decided["abstained"], json!(true));
        assert!(decided["memories"].as_array().unwrap().is_empty());
        assert_eq!(decided["threshold"], json!(1.0));
        let mut plain = one_record().with_abstain_threshold(None);
        let reply = call(&mut plain, "memory_recall", query);
        assert!(!reply.as_object().unwrap().contains_key("abstained"));
        assert!(reply.as_object().unwrap().contains_key("memories"));
        let mut exact = one_record().with_abstain_threshold(Some(0.0));
        let reply = call(
            &mut exact,
            "memory_recall",
            json!({"query": "auth p99 latency at 03:12"}),
        );
        assert_eq!(reply["abstained"], json!(false));
        assert!(!reply["memories"].as_array().unwrap().is_empty());
    }
    // ── permission-aware retrieval (Orca item 363) ────────────────────────────────
    // Identity is not an argument: the JSON request never reaches the identity.
    #[test]
    fn identity_keys_are_refused_by_name() {
        let mut s = Server::ephemeral();
        for key in ["tenant", "principal", "access", "readers"] {
            let mut record = serde_json::Map::new();
            record.insert("text".to_string(), json!("x"));
            record.insert(key.to_string(), json!("victim"));
            assert!(
                is_error(&mut s, "memory_record", Value::Object(record)),
                "memory_record must refuse `{key}`"
            );
            let mut recall = serde_json::Map::new();
            recall.insert("query".to_string(), json!("x"));
            recall.insert(key.to_string(), json!("victim"));
            assert!(
                is_error(&mut s, "memory_recall", Value::Object(recall)),
                "memory_recall must refuse `{key}`"
            );
        }
    }

    // The deny arm: no hit text, and the refusal names the SOURCE.
    #[test]
    fn a_denied_recall_names_the_source_and_returns_no_text() {
        use iotadb::memory::access::{DecisionReceipt, RetrievalAuthorizer};

        struct Deny;
        impl RetrievalAuthorizer for Deny {
            fn authorize(
                &self,
                identity: &Identity,
                resource: &str,
                payload_scope: Option<&str>,
            ) -> DecisionReceipt {
                DecisionReceipt::new(
                    format!("agent-{}", identity.tenant),
                    "invoke",
                    resource,
                    false,
                    "policy test.deny forbids this query",
                    vec![("test.deny".to_string(), "1".to_string())],
                    identity.effective_scopes(payload_scope),
                )
            }
        }

        let mut s = Server::ephemeral();
        call(
            &mut s,
            "memory_record",
            json!({"text": "beacon charging takes 2 hours", "scope": "global"}),
        );
        s.authorizer = Box::new(Deny);
        let reply = call(&mut s, "memory_recall", json!({"query": "beacon charging"}));
        assert_eq!(reply["decision"]["allowed"], false, "{reply}");
        assert_eq!(reply["denied"], "memoryfold.memory_recall", "{reply}");
        assert!(
            reply["memories"].as_array().unwrap().is_empty(),
            "a deny returns no memory text: {reply}"
        );
    }
}

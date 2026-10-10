//! memoryfold-mcp: `MemoryStore` as a stdio MCP server, with a **durable** journal.
//!
//! Tools:
//! - `memory_record { text, scope?, source? }`: ingest through `MemOpsPolicy`; persisted.
//! - `memory_recall { query, scope?, limit? }`: fused retrieval; persisted snapshot.
//! - `memory_forget { id }`: retract; persisted.
//! - `doc_index { doc_id, path? | text?, format? }`: build a PageIndex-shaped document tree;
//!   the doc text is journaled, so the index survives the source file moving.
//! - `doc_search { query, doc_id?, beam?, max_hits? }`: PageIndex tree walk.
//! - `import-orphans [--dry-run]`: fold the legacy JSONL stores and orphan `.webfold/memory.kvlog`
//!   files into the canonical `<dir>/memoryfold.kvlog`. Idempotent: re-runs add zero events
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
//!    `memoryfold/memoryfold.kvlog` (a kleis `.kvlog` collection, the sangdb kvlog spec twin).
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

use memoryfold::doctree::{render_tree, DocTree, WalkParams};
use memoryfold::journal::{
    Journal, JournalEvent, JsonlJournal, KvlogJournal, RecordDecision, KVLOG_COLL,
};
use memoryfold::{FusionModel, MemOpsPolicy, MemoryOp, MemoryRecord, MemoryStore};
use serde_json::{json, Value};

const PROTOCOL: &str = "2025-06-18";
/// Journal line format written by this build. Lines without `"v"` are legacy.
const JOURNAL_VERSION: u64 = 2;

struct Journal {
    path: PathBuf,
    /// Opened read + append: appends always land at the end, reads use `read_off`.
    file: File,
    /// Bytes of the journal already applied (always at a line boundary).
    read_off: u64,
}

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
}

fn decision_fields(op: &MemoryOp) -> (&'static str, Option<usize>) {
    match op {
        MemoryOp::Add => ("add", None),
        MemoryOp::Supersede { supersedes } => ("supersede", Some(*supersedes)),
        MemoryOp::Noop { .. } => ("noop", None),
    }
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
            meta: HashMap::new(),
            journal: None,
            next_id: 0,
            docs: HashMap::new(),
            warnings: Vec::new(),
            applied_through: 0,
        }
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
        let Some(j) = self.journal.as_mut() else { return Ok(()) };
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
            JournalEvent::Record { id, decision, text, scope, source, session } => {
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
                    RecordDecision::Supersede { supersedes } => MemoryOp::Supersede { supersedes: *supersedes },
                    RecordDecision::Noop { .. } => MemoryOp::Noop { duplicate_of: id.saturating_sub(1) },
                };
                let record = MemoryRecord::from_text(id, session, 0, source.clone(), false, &text);
                self.store.apply_recorded(record, &op);
                self.meta.insert(id, (scope, source, false));
                if id >= self.next_id {
                    self.next_id = id + 1;
                }
            }
            JournalEvent::Forget { id } => {
                if let Some(m) = self.meta.get_mut(&id) {
                    m.2 = true;
                }
                self.store.retract(id);
            }
            JournalEvent::Doc { doc_id, text, path, format } => {
                if let Some(text) = text {
                    let tree = build_tree(&text, &format);
                    self.docs.insert(doc_id, (tree, path));
                } else {
                    self.warnings.push(format!(
                        "doc `{doc_id}` was indexed by path only and the text is missing; the document is NOT searchable until re-indexed with text"
                    ));
                }
            }
        }
        j.file.write_all(line.as_bytes()).map_err(|e| err("cannot write", e, &j.path))?;
        j.file.sync_data().map_err(|e| err("cannot sync", e, &j.path))?;
        j.read_off = j.file.metadata().map_err(|e| err("cannot stat", e, &j.path))?.len();
        Ok(())
    }

    fn durable(&self) -> bool {
        self.journal.is_some()
    }

    fn print_startup_warning_if_any(&self) {
        for w in &self.warnings {
            eprintln!("memoryfold-mcp: warning: {w}");
        }
    }

    fn record(&mut self, args: &Value) -> Result<Value, String> {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .filter(|t| !t.trim().is_empty())
            .ok_or("`text` is required")?
            .to_string();
        let scope = args
            .get("scope")
            .and_then(Value::as_str)
            .unwrap_or("global")
            .to_string();
        let source = args.get("source").and_then(Value::as_str).map(str::to_string);
        let session = today();

        // Pull any new events from other processes first so the policy's candidate tail
        // is current (this is the read step in the read-modify-write below).
        self.refresh_and_apply()?;
        let id = self.next_id;
        let record = MemoryRecord::from_text(id, session, 0, source.clone(), false, &text);
        let op = self.store.ingest(record.clone(), &self.policy);
        let outcome = match &op {
            MemoryOp::Add => json!({"op": "add", "id": id}),
            MemoryOp::Noop { duplicate_of } => json!({"op": "noop", "duplicate_of": duplicate_of}),
            MemoryOp::Supersede { supersedes } => json!({"op": "supersede", "id": id, "supersedes": supersedes}),
        };

        // Durable first; only then change memory. A failed write leaves nothing applied.
        if !matches!(op, MemoryOp::Noop { .. }) {
            let decision = match &op {
                MemoryOp::Add => RecordDecision::Add,
                MemoryOp::Supersede { supersedes } => RecordDecision::Supersede { supersedes: *supersedes },
                MemoryOp::Noop { .. } => unreachable!(),
            };
            let event = JournalEvent::Record {
                id,
                decision,
                text: text.clone(),
                scope: scope.clone(),
                source: source.clone(),
                session,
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
                MemoryRecord::from_text(id, session, 0, source.clone(), false, &text),
                &op,
            );
            self.meta.insert(id, (scope, source, false));
            self.next_id = id + 1;
            let _ = seq; // surfaced in the reply below for callers that want the journal seq
            let mut out = outcome;
            out["durable"] = json!(self.durable());
            out["seq"] = json!(seq);
            if !self.durable() {
                out["warning"] = json!("EPHEMERAL store: this memory is NOT saved and is lost when the server exits");
            }
            return Ok(out);
        }
        // Noop: do not journal, do not advance the id, but still return a useful reply.
        let mut out = outcome;
        out["durable"] = json!(self.durable());
        if !self.durable() {
            out["warning"] = json!("EPHEMERAL store: this memory is NOT saved and is lost when the server exits");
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
        // Pull any new events so the search sees what other processes just wrote.
        self.refresh_and_apply()?;
        let hits = self.store.search(query, today(), limit * 4, &self.fusion);
        let mut out = Vec::new();
        for hit in hits {
            let Some((rec_scope, source, retracted)) = self.meta.get(&hit.id) else { continue };
            if *retracted || scope.is_some_and(|s| s != rec_scope) {
                continue;
            }
            let Some(record) = self.store.record(hit.id) else { continue };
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
            (Some(path), _) => fs::read_to_string(path)
                .map_err(|e| format!("cannot read {path}: {e}"))?,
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
            reply["warning"] = json!("EPHEMERAL store: this document is NOT saved and is lost when the server exits");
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
        hits.sort_by(|a, b| b["score"].as_f64().partial_cmp(&a["score"].as_f64()).unwrap_or(std::cmp::Ordering::Equal));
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
            None => return Err(format!("unknown memory id {id} (store has {} records)", self.store.len())),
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

    fn store_path_for_reply(&self) -> String {
        match &self.journal {
            Some(j) => j.aof_path().to_string_lossy().into_owned(),
            None => "<ephemeral>".into(),
        }
    }
}

fn build_tree(text: &str, format: &str) -> DocTree {
    if format == "pdf_text" {
        DocTree::from_pdf_text(text)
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
                "source": {"type": "string", "description": "Where it came from: commit, PR URL, Operately task id."}
            }, "required": ["text"]}
        },
        {
            "name": "memory_recall",
            "description": "Recall memories relevant to a query (fused lexical, semantic, entity and recency ranking).",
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
                "format": {"type": "string", "enum": ["markdown", "pdf_text"]}
            }, "required": ["doc_id"]}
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
            "name": "import_orphans",
            "description": "Fold the legacy JSONL store and the orphan `.webfold/memory.kvlog` files into the canonical `<dir>/memoryfold.kvlog`. Idempotent (a re-run adds zero events because the canonical store is the only writer). Never deletes or modifies the originals.",
            "inputSchema": {"type": "object", "properties": {
                "dry_run": {"type": "boolean", "description": "Print the plan and the counts without writing to the canonical store."}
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
            let name = msg.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
            let args = msg.pointer("/params/arguments").cloned().unwrap_or(json!({}));
            let outcome = match name {
                "memory_record" => server.record(&args),
                "memory_recall" => server.recall(&args),
                "memory_forget" => server.forget(&args),
                "doc_index" => server.doc_index(&args),
                "doc_search" => server.doc_search(&args),
                "import_orphans" => import_orphans(server, &args),
                other => Err(format!("unknown tool `{other}`")),
            };
            Ok(match outcome {
                Ok(value) => json!({"content": [{"type": "text", "text": value.to_string()}], "structuredContent": value}),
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
        return match run_import_orphans(dry_run) {
            Ok(report) => {
                println!("{}", serde_json::to_string_pretty(&report).unwrap_or_default());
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
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&mut server, &msg),
            Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": e.to_string()}})),
        };
        if let Some(reply) = reply {
            let _ = writeln!(stdout, "{reply}");
            let _ = stdout.flush();
        }
    }
    ExitCode::SUCCESS
}

/// Discover and ingest every orphan store that A7 names. The canonical store is the ONLY
/// writer; we never delete or modify the originals. Idempotent: a re-run adds zero events
/// because the canonical store is the single sink.
fn run_import_orphans(dry_run: bool) -> Result<Value, String> {
    let dir = store_dir();
    let sources = discover_orphan_stores(&dir);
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
                // The legacy `.webfold/memory.kvlog` files are hex-encoded msgpack maps
                // (the `rel.kvlog` mention index is a different schema and is skipped).
                match memoryfold::journal::LegacyKvlogJournal::probe(&path) {
                    memoryfold::journal::LegacyKind::Records => {
                        if dry_run {
                            let importer = memoryfold::journal::LegacyKvlogJournal::open(&path)?;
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
                            let importer = memoryfold::journal::LegacyKvlogJournal::open(&path)?;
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
                    memoryfold::journal::LegacyKind::RelationIndex => {
                        json!({
                            "kind": "kvlog-legacy",
                            "path": path.to_string_lossy(),
                            "status": "skipped",
                            "reason": "relation index (memory:rec:N#mentions); re-derivable from the records it indexes, not imported",
                        })
                    }
                    memoryfold::journal::LegacyKind::Unknown => {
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

/// A7's fragmentation list plus the two big real orphans named in the follow-up task
/// (`~/projects/.webfold/memory.kvlog`, the webfold-coding-agent `--repo` store), with
/// the current canonical store skipped. Re-scans on every invocation — cheap (a few
/// `exists` checks) and matches the idempotent model.
fn discover_orphan_stores(canonical_dir: &Path) -> Vec<OrphanSource> {
    let canonical = canonical_dir.join(format!("{KVLOG_COLL}.kvlog"));
    let mut out = Vec::new();
    let home = env::var("HOME").unwrap_or_default();
    let candidates: Vec<PathBuf> = vec![
        PathBuf::from(&home).join(".local/share/memoryfold/store.jsonl"),
        PathBuf::from(&home).join(".memoryfold/memory.kvlog"),
        PathBuf::from(&home).join(".memoryfold/rel.kvlog"),
        PathBuf::from(&home).join(".webfold/memory.kvlog"),
        PathBuf::from(&home).join("projects/.webfold/memory.kvlog"),
        PathBuf::from(&home).join("projects/webfold-coding-agent/--repo/.webfold/memory.kvlog"),
    ];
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
        return Err("import_orphans requires a durable store (start without MEMORYFOLD_EPHEMERAL=1)".into());
    }
    let report = run_import_orphans(dry_run)?;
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
        assert!(err.contains("cannot create store dir") || err.contains("cannot open journal"), "{err}");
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
            let a = call(&mut s, "memory_record", json!({"text": "intent fleet supervise refills capacity without a lead turn"}));
            assert_eq!(a["durable"], true);
            let _b = call(&mut s, "memory_record", json!({"text": "the Pi gate Override modal hung unattended agents"}));
            let f = call(&mut s, "memory_forget", json!({"id": 1}));
            assert_eq!(f["retracted"], true);
        }
        let mut s = Server::open(&dir).unwrap();
        let hits = s.recall(&json!({"query": "fleet supervise refills"})).unwrap();
        assert!(hits["memories"][0]["text"].as_str().unwrap().contains("supervise"));
        let gone = s.recall(&json!({"query": "Pi gate Override modal"})).unwrap();
        assert!(gone["memories"].as_array().unwrap().iter().all(|m| m["id"] != 1));
        let _ = fs::remove_dir_all(&dir);
    }

    // Protocol surface still works.
    #[test]
    fn protocol_initialize_and_list() {
        let dir = scratch_dir("proto");
        let mut s = Server::open(&dir).unwrap();
        let init = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "memoryfold");
        let list = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 6);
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
        assert!(r["store_path"].as_str().unwrap().contains("memoryfold.kvlog"));
        let hits = call(&mut s, "doc_search", json!({"query": "how are api keys stored", "max_hits": 3}));
        let top = &hits["hits"][0];
        let title = top["title"].as_str().unwrap();
        assert!(title == "API keys" || title == "Provisioning", "top hit was {title}");
        assert!(top["text"].as_str().unwrap().contains("hashed"));
        let billing = call(&mut s, "doc_search", json!({"query": "idempotency key for usage events", "max_hits": 1}));
        let billing_title = billing["hits"][0]["title"].as_str().unwrap();
        assert!(billing_title == "OpenMeter" || billing_title == "Billing", "top hit was {billing_title}");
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
        let a = call(&mut two, "memory_record", json!({"text": "A recorded by session two", "scope": "t"}));
        let b = call(&mut two, "memory_record", json!({"text": "B recorded by session two", "scope": "t"}));
        assert_eq!((a["id"].as_u64(), b["id"].as_u64()), (Some(0), Some(1)));
        drop(two);
        let mut one = Server::open(&dir).unwrap();
        let c = call(&mut one, "memory_record", json!({"text": "C recorded by session one", "scope": "t"}));
        assert_eq!(c["id"].as_u64(), Some(2), "ids must be global across sessions");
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
        assert!(texts.iter().any(|t| t.starts_with("A recorded")), "A must survive: {texts:?}");
        assert!(texts.iter().any(|t| t.starts_with("B recorded")), "B must survive: {texts:?}");
        assert!(!texts.iter().any(|t| t.starts_with("C recorded")), "C was forgotten: {texts:?}");
        // Double forget / unknown id is an error.
        assert!(is_error(&mut one, "memory_forget", json!({"id": 2})), "double forget is an error");
        assert!(is_error(&mut one, "memory_forget", json!({"id": 99})), "unknown id is an error");
        let _ = fs::remove_dir_all(&dir);
    }

    // C4 control: a doc that was indexed with text survives its source file being deleted,
    // because the content is journaled. The OLD build re-read the path on every start.
    #[test]
    fn an_indexed_document_survives_its_source_file_being_deleted() {
        let dir = scratch_dir("docs");
        let src = dir.join("plan.md");
        fs::write(&src, "# Plan\n\n## Rollback\n\nRestore the previous generation by manifest.\n").unwrap();
        {
            let mut s = Server::open(&dir).unwrap();
            let r = call(&mut s, "doc_index", json!({"doc_id": "plan", "path": src.to_str().unwrap()}));
            assert_eq!(r["durable"], true);
        }
        fs::remove_file(&src).unwrap();
        let mut s = Server::open(&dir).unwrap();
        let hits = call(&mut s, "doc_search", json!({"query": "restore previous generation"}));
        assert!(!hits["hits"].as_array().unwrap().is_empty(), "document must still be searchable");
        assert!(hits["warnings"].is_null(), "no warning for a v3 document with text: {hits}");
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
        let importer = memoryfold::journal::JsonlJournal::open(&jsonl).unwrap();
        let mut target = memoryfold::journal::KvlogJournal::open(&dir, KVLOG_COLL).unwrap();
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
        let mut s2 = Server::open(&dir).unwrap();
        let forgotten = call(
            &mut s2,
            "memory_recall",
            json!({"query": "stopped compiling"}),
        );
        let forgotten_hits = forgotten["memories"].as_array().cloned().unwrap_or_default();
        assert!(
            !forgotten_hits.iter().any(|m| m["text"].as_str().unwrap_or("").contains("stopped compiling")),
            "the forget must retract the second imported record: {forgotten_hits:?}"
        );
        assert!(
            forgotten_hits.iter().any(|m| m["text"].as_str().unwrap_or("") == "seed"),
            "the seed at canonical id 1 must survive: {forgotten_hits:?}"
        );
        let sibling = call(
            &mut s2,
            "memory_recall",
            json!({"query": "Override modal hung unattended agents"}),
        );
        let sibling_hits = sibling["memories"].as_array().cloned().unwrap_or_default();
        assert!(
            sibling_hits.iter().any(|m| m["text"].as_str().unwrap_or("").contains("Override modal")),
            "the sibling imported record must still recall: {sibling_hits:?}"
        );
        // Second ingest: zero new events.
        let importer2 = memoryfold::journal::JsonlJournal::open(&jsonl).unwrap();
        let report2 = importer2.ingest_into(&mut target).unwrap();
        assert_eq!(report2.in_count, 4);
        assert_eq!(report2.out_count, 0, "a re-run of the same import adds zero events");
        let events_after = target.replay().unwrap();
        assert_eq!(events_after.len(), 5, "store unchanged after the idempotent re-run");
        let _ = fs::remove_dir_all(&dir);
    }

    // The canonical store path: MEMORYFOLD_STORE wins over XDG and HOME; empty values
    // fall through. Pure-function tests (no env mutation in the test process).
    #[test]
    fn store_dir_precedence_obeys_the_env_contract() {
        assert_eq!(
            store_dir_from(Some("/custom/store".into()), Some("/xdg".into()), Some("/home".into())),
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

    // ---- persistence contract (each test is a control: the old build FAILED it) ----

    #[test]
    fn a_read_only_journal_refuses_to_start_instead_of_silently_keeping_memory_only() {
        let path = temp_store("readonly");
        fs::write(&path, "").unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o444);
        fs::set_permissions(&path, perms).unwrap();
        // root ignores file modes; the property is only observable for an unprivileged user.
        if OpenOptions::new().append(true).open(&path).is_ok() {
            return;
        }
        let err = Server::open(Some(path.clone())).err().expect("must refuse to start");
        assert!(err.contains("cannot open journal"), "{err}");
        let mut perms = fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o644);
        let _ = fs::set_permissions(&path, perms);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_failed_write_is_an_error_and_the_memory_is_not_applied() {
        // A journal handle that can be read and locked but not written: every append fails, which is
        // what a full disk or a revoked permission looks like to the server. The OLD build swallowed
        // the error and answered {"op":"add"}.
        let path = temp_store("failwrite");
        fs::write(&path, "").unwrap();
        let mut s = Server::ephemeral();
        s.journal = Some(Journal { path: path.clone(), file: File::open(&path).unwrap(), read_off: 0 });
        assert!(is_error(&mut s, "memory_record", json!({"text": "this write must fail loudly"})));
        assert!(is_error(&mut s, "doc_index", json!({"doc_id": "d", "text": "# T\n\nbody\n"})));
        assert_eq!(s.docs.len(), 0, "a document whose write failed must not be searchable either");
        let _ = fs::remove_file(&path);
        assert_eq!(s.store.len(), 0, "a memory whose write failed must not exist in memory either");
        let hits = s.recall(&json!({"query": "write must fail"})).unwrap();
        assert!(hits["memories"].as_array().unwrap().is_empty());
    }

    #[test]
    fn two_sessions_share_one_id_space_and_forget_hits_the_named_record() {
        let path = temp_store("twosessions");
        let mut one = Server::open(Some(path.clone())).unwrap(); // stays open with a stale view
        let mut two = Server::open(Some(path.clone())).unwrap();
        let a = call(&mut two, "memory_record", json!({"text": "A recorded by session two", "scope": "t"}));
        let b = call(&mut two, "memory_record", json!({"text": "B recorded by session two", "scope": "t"}));
        assert_eq!((a["id"].as_u64(), b["id"].as_u64()), (Some(0), Some(1)));
        // The OLD build gave this record id 0 (its own counter) and `forget(0)` then deleted A.
        let c = call(&mut one, "memory_record", json!({"text": "C recorded by session one", "scope": "t"}));
        assert_eq!(c["id"].as_u64(), Some(2), "ids must be global across sessions");
        let f = call(&mut one, "memory_forget", json!({"id": 2}));
        assert_eq!(f["retracted"], true);
        let mut fresh = Server::open(Some(path.clone())).unwrap();
        let texts: Vec<String> = fresh.recall(&json!({"query": "recorded by session", "limit": 10})).unwrap()["memories"]
            .as_array().unwrap().iter().map(|m| m["text"].as_str().unwrap().to_string()).collect();
        assert!(texts.iter().any(|t| t.starts_with("A recorded")), "A must survive: {texts:?}");
        assert!(texts.iter().any(|t| t.starts_with("B recorded")), "B must survive: {texts:?}");
        assert!(!texts.iter().any(|t| t.starts_with("C recorded")), "C was forgotten: {texts:?}");
        // and a stale reader sees the other session's records without restarting
        let seen = two.recall(&json!({"query": "recorded by session one"})).unwrap();
        assert!(seen["memories"].as_array().unwrap().iter().all(|m| !m["text"].as_str().unwrap().starts_with("C recorded")));
        assert!(is_error(&mut one, "memory_forget", json!({"id": 2})), "double forget is an error");
        assert!(is_error(&mut one, "memory_forget", json!({"id": 99})), "unknown id is an error");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn an_indexed_document_survives_its_source_file_being_deleted() {
        let path = temp_store("docs");
        let src = path.with_extension("md");
        fs::write(&src, "# Plan\n\n## Rollback\n\nRestore the previous generation by manifest.\n").unwrap();
        {
            let mut s = Server::open(Some(path.clone())).unwrap();
            let r = call(&mut s, "doc_index", json!({"doc_id": "plan", "path": src.to_str().unwrap()}));
            assert_eq!(r["durable"], true);
        }
        fs::remove_file(&src).unwrap(); // the OLD build re-read this path on every start and lost the document
        let mut s = Server::open(Some(path.clone())).unwrap();
        let hits = call(&mut s, "doc_search", json!({"query": "restore previous generation"}));
        assert!(!hits["hits"].as_array().unwrap().is_empty(), "document must still be searchable");
        assert!(hits["warnings"].is_null(), "no warning for a v2 document");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_legacy_path_only_document_whose_file_is_gone_is_a_warning_not_a_silent_drop() {
        let path = temp_store("legacydoc");
        fs::write(&path, "{\"doc_id\":\"gone\",\"format\":\"markdown\",\"op\":\"doc\",\"path\":\"/nonexistent/dir/gone.md\"}\n").unwrap();
        let mut s = Server::open(Some(path.clone())).unwrap();
        let hits = call(&mut s, "doc_search", json!({"query": "anything"}));
        assert!(hits["warnings"].to_string().contains("gone"), "{hits}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_torn_tail_is_isolated_and_does_not_swallow_the_next_record() {
        let path = temp_store("torn");
        {
            let mut s = Server::open(Some(path.clone())).unwrap();
            call(&mut s, "memory_record", json!({"text": "before the crash: durable record one"}));
        }
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"op\":\"record\",\"text\":\"half a line from a crashed wri").unwrap(); // no newline
        drop(f);
        {
            let mut s = Server::open(Some(path.clone())).unwrap();
            let r = call(&mut s, "memory_record", json!({"text": "after the crash: durable record two"}));
            assert_eq!(r["id"].as_u64(), Some(1));
        }
        let mut s = Server::open(Some(path.clone())).unwrap();
        let hits = s.recall(&json!({"query": "durable record", "limit": 10})).unwrap();
        assert_eq!(hits["memories"].as_array().unwrap().len(), 2, "{hits}");
        assert!(hits["warnings"].to_string().contains("corrupt"), "the torn line must be counted: {hits}");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_legacy_journal_replays_with_the_same_ids_and_new_writes_continue_after_it() {
        let path = temp_store("legacy");
        fs::write(&path, concat!(
            "{\"op\":\"record\",\"scope\":\"billing\",\"session\":20731,\"source\":null,\"text\":\"Billing backend is OpenMeter, Meteroid is dead\"}\n",
            "{\"op\":\"record\",\"scope\":\"intent\",\"session\":20731,\"source\":null,\"text\":\"intent main stopped compiling after a dropped fold module\"}\n",
            "{\"op\":\"record\",\"scope\":\"intent\",\"session\":20731,\"source\":null,\"text\":\"the Pi gate Override modal hung unattended agents\"}\n",
            "{\"op\":\"forget\",\"id\":1}\n",
        )).unwrap();
        let mut s = Server::open(Some(path.clone())).unwrap();
        assert_eq!(s.store.len(), 3, "legacy ids 0..=2 preserved");
        let r = call(&mut s, "memory_record", json!({"text": "a brand new memory about lorelake chunks"}));
        assert_eq!(r["id"].as_u64(), Some(3), "new ids continue after the legacy ones");
        let gone = s.recall(&json!({"query": "intent main stopped compiling"})).unwrap();
        assert!(gone["memories"].as_array().unwrap().iter().all(|m| m["id"] != 1), "legacy forget still applies");
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn replay_applies_the_recorded_decision_not_the_current_policy() {
        // Two identical texts. A policy that dedups would Noop the second. The journal says it was
        // ADDED, so replay must keep both: history is not re-decided after an update.
        let path = temp_store("decided");
        let text = "Billing backend is OpenMeter, Meteroid is dead";
        let line = |id: u32, seq: u32| format!("{{\"v\":2,\"seq\":{seq},\"op\":\"record\",\"id\":{id},\"decision\":\"add\",\"text\":\"{text}\",\"scope\":\"b\",\"source\":null,\"session\":20731}}\n");
        fs::write(&path, format!("{}{}", line(0, 1), line(1, 2))).unwrap();
        let s = Server::open(Some(path.clone())).unwrap();
        assert_eq!(s.store.len(), 2, "both recorded adds must survive replay");
        assert!(s.warnings.is_empty(), "{:?}", s.warnings);
        let _ = fs::remove_file(&path);
    }
}

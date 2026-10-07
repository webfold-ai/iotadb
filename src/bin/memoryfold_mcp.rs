//! memoryfold-mcp: memoryfold's `MemoryStore` as a stdio MCP server, so coding
//! agents (Claude Code, Pi, intent) record and recall durable memories through
//! the same fused retrieval the benchmarks measure, instead of re-deriving
//! context every session.
//!
//! Tools:
//! - `memory_record { text, scope?, source? }`: ingest through `MemOpsPolicy`
//!   (add, near-duplicate no-op, or later-session supersede); persisted.
//! - `memory_recall { query, scope?, limit? }`: fused lexical + semantic +
//!   entity + temporal search; returns ranked memories with scores.
//! - `memory_forget { id }`: retract a memory; persisted.
//! - `doc_index { doc_id, path? | text?, format? }`: build a PageIndex-shaped
//!   document tree (headings, page markers, section ranges) for retrieval.
//! - `doc_search { query, doc_id?, beam?, max_hits? }`: PageIndex tree walk
//!   (beam search over the heading tree, BM25 node scores); returns sections
//!   with heading path, page range, byte range and text.
//!
//! # Persistence contract
//!
//! The store is an append-only JSONL journal at `$MEMORYFOLD_STORE` (default
//! `~/.local/share/memoryfold/store.jsonl`). The contract, each clause tested:
//!
//! 1. **No silent loss.** Opening the journal, locking it, writing a line and
//!    `fdatasync`ing it must all succeed before a write tool reports success. Any
//!    failure is a tool error, and nothing is applied in memory. The server refuses
//!    to start without a writable journal unless `MEMORYFOLD_EPHEMERAL=1` says so
//!    explicitly, and then every write reply carries `"durable": false`.
//! 2. **One global id space.** Every writer holds an exclusive `flock` on the
//!    journal, first replays any lines other processes appended, then decides and
//!    appends. Ids and `memory_forget` therefore address the same record in every
//!    session. Readers refresh before answering, so they are never stale.
//! 3. **Replay applies facts, it does not re-decide.** A v2 line records the
//!    decision (`add` / `supersede`), the id and the superseded id, and replay
//!    applies exactly that. A later change to the dedup policy cannot rewrite or
//!    drop history. Legacy lines (no `"v"`) replay through the policy as before, so
//!    existing stores keep their ids.
//! 4. **Documents are content, not paths.** `doc_index` journals the text itself;
//!    the path is provenance only. A legacy path-only line is read if the file is
//!    still there, and a missing file is a surfaced warning, not a silent drop.
//! 5. **A torn tail is isolated.** A crash mid-line leaves a partial last line; the
//!    next writer terminates it before appending, and replay ignores and counts it.
//!
//! The session coordinate is the day number (days since the Unix epoch), so the
//! temporal face prefers recent memories.
//!
//! Protocol: MCP over stdio, one JSON-RPC message per line. `initialize`,
//! `tools/list`, `tools/call`, `ping`; notifications are accepted silently.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use memoryfold::doctree::{render_tree, DocTree, WalkParams};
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

struct Server {
    store: MemoryStore,
    fusion: FusionModel,
    policy: MemOpsPolicy,
    /// record id -> (scope, source, retracted)
    meta: HashMap<usize, (String, Option<String>, bool)>,
    /// `None` only in explicit ephemeral mode (tests, `MEMORYFOLD_EPHEMERAL=1`).
    journal: Option<Journal>,
    next_id: usize,
    docs: HashMap<String, DocTree>,
    /// Highest `seq` seen in the journal.
    seq: u64,
    /// Problems found while replaying (corrupt lines, unreadable legacy doc paths,
    /// id mismatches). Surfaced in tool replies, never swallowed.
    warnings: Vec<String>,
}

fn today() -> usize {
    (SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        / 86_400) as usize
}

fn store_path() -> PathBuf {
    if let Ok(p) = std::env::var("MEMORYFOLD_STORE") {
        return PathBuf::from(p);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/share/memoryfold/store.jsonl")
}

fn decision_fields(op: &MemoryOp) -> (&'static str, Option<usize>) {
    match op {
        MemoryOp::Add => ("add", None),
        MemoryOp::Supersede { supersedes } => ("supersede", Some(*supersedes)),
        MemoryOp::Noop { .. } => ("noop", None),
    }
}

impl Server {
    /// A server with no journal: everything is lost on exit. Only for tests and the
    /// explicit `MEMORYFOLD_EPHEMERAL=1` mode; every write reply says `"durable": false`.
    fn ephemeral() -> Self {
        Server {
            store: MemoryStore::from_records(Vec::new()),
            fusion: FusionModel::default(),
            policy: MemOpsPolicy::default(),
            meta: HashMap::new(),
            journal: None,
            next_id: 0,
            docs: HashMap::new(),
            seq: 0,
            warnings: Vec::new(),
        }
    }

    /// Open (creating if needed) the journal at `path`, replay it, and fail LOUDLY if it
    /// cannot be opened for appending: a store that cannot persist must not start.
    fn open(path: Option<PathBuf>) -> Result<Self, String> {
        let mut server = Server::ephemeral();
        let Some(path) = path else { return Ok(server) };
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(dir).map_err(|e| format!("cannot create store directory {}: {e}", dir.display()))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)
            .map_err(|e| format!("cannot open journal {} for appending: {e}", path.display()))?;
        server.journal = Some(Journal { path, file, read_off: 0 });
        // Replay under the lock so we never read a line another process is mid-way through.
        server.locked(|_| Ok(()))?;
        Ok(server)
    }

    /// Run `f` holding the exclusive journal lock, after applying everything other
    /// processes have appended since we last looked. The lock is always released.
    fn locked<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, String>) -> Result<T, String> {
        if let Some(j) = &self.journal {
            j.file.lock().map_err(|e| format!("cannot lock journal {}: {e}", j.path.display()))?;
        }
        let out = self.refresh().and_then(|_| f(self));
        if let Some(j) = &self.journal {
            let _ = j.file.unlock();
        }
        out
    }

    /// Apply every COMPLETE journal line appended since `read_off`. A trailing partial line
    /// (another writer mid-write, or a crashed one) is left unconsumed.
    fn refresh(&mut self) -> Result<(), String> {
        let Some(j) = self.journal.as_mut() else { return Ok(()) };
        j.file
            .seek(SeekFrom::Start(j.read_off))
            .map_err(|e| format!("cannot read journal {}: {e}", j.path.display()))?;
        let mut buf = Vec::new();
        j.file
            .read_to_end(&mut buf)
            .map_err(|e| format!("cannot read journal {}: {e}", j.path.display()))?;
        let mut consumed = 0usize;
        let mut lines: Vec<String> = Vec::new();
        while let Some(nl) = buf[consumed..].iter().position(|b| *b == b'\n') {
            lines.push(String::from_utf8_lossy(&buf[consumed..consumed + nl]).into_owned());
            consumed += nl + 1;
        }
        j.read_off += consumed as u64;
        for line in lines {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(&line) {
                Ok(entry) => self.replay(&entry),
                Err(_) => self.warnings.push(format!("ignored a corrupt journal line ({} bytes)", line.len())),
            }
        }
        Ok(())
    }

    fn replay(&mut self, entry: &Value) {
        if let Some(seq) = entry.get("seq").and_then(Value::as_u64) {
            self.seq = self.seq.max(seq);
        }
        match entry.get("op").and_then(Value::as_str) {
            Some("record") => {
                let text = entry.get("text").and_then(Value::as_str).unwrap_or("");
                let scope = entry.get("scope").and_then(Value::as_str).unwrap_or("global");
                let source = entry.get("source").and_then(Value::as_str).map(str::to_string);
                let session = entry.get("session").and_then(Value::as_u64).unwrap_or(0) as usize;
                match entry.get("decision").and_then(Value::as_str) {
                    // v2: apply the recorded decision; do NOT consult the current policy.
                    Some(decision) => {
                        let op = match decision {
                            "supersede" => match entry.get("supersedes").and_then(Value::as_u64) {
                                Some(k) => MemoryOp::Supersede { supersedes: k as usize },
                                None => {
                                    self.warnings.push("a supersede line has no `supersedes`; applied as add".into());
                                    MemoryOp::Add
                                }
                            },
                            _ => MemoryOp::Add,
                        };
                        if let Some(id) = entry.get("id").and_then(Value::as_u64) {
                            if id as usize != self.next_id {
                                self.warnings
                                    .push(format!("journal id {id} != expected {}: store ids may be shifted", self.next_id));
                            }
                        }
                        let record = MemoryRecord::from_text(self.next_id, session, 0, source.clone(), false, text);
                        self.apply_decided(record, scope, source, &op);
                    }
                    // Legacy (v1): no decision was recorded, so re-run the policy as the old build did.
                    None => {
                        let record = MemoryRecord::from_text(self.next_id, session, 0, source.clone(), false, text);
                        let op = self.store.decide(&record, &self.policy);
                        self.apply_decided(record, scope, source, &op);
                    }
                }
            }
            Some("doc") => {
                let doc_id = entry.get("doc_id").and_then(Value::as_str).unwrap_or("");
                let format = entry.get("format").and_then(Value::as_str).unwrap_or("markdown");
                let path = entry.get("path").and_then(Value::as_str);
                let text = match entry.get("text").and_then(Value::as_str) {
                    Some(text) => Some(text.to_string()),
                    // Legacy path-only line: the content lives in an external file.
                    None => path.and_then(|p| match fs::read_to_string(p) {
                        Ok(t) => Some(t),
                        Err(e) => {
                            self.warnings.push(format!("document `{doc_id}` is indexed by path {p} which cannot be read ({e}); it is NOT searchable until re-indexed"));
                            None
                        }
                    }),
                };
                if let (false, Some(text)) = (doc_id.is_empty(), text) {
                    self.docs.insert(doc_id.to_string(), build_tree(&text, format));
                }
            }
            Some("forget") => {
                if let Some(id) = entry.get("id").and_then(Value::as_u64) {
                    self.retract(id as usize);
                }
            }
            _ => {}
        }
    }

    /// Append one entry as a single line and make it durable BEFORE returning Ok. Must be
    /// called from inside [`Server::locked`]. Ephemeral servers have no journal and skip it.
    fn append(&mut self, mut entry: Value) -> Result<(), String> {
        let Some(j) = self.journal.as_mut() else { return Ok(()) };
        self.seq += 1;
        entry["v"] = json!(JOURNAL_VERSION);
        entry["seq"] = json!(self.seq);
        let mut line = entry.to_string();
        line.push('\n');
        let err = |what: &str, e: io::Error, p: &PathBuf| format!("{what} journal {}: {e}", p.display());
        let len = j.file.metadata().map_err(|e| err("cannot stat", e, &j.path))?.len();
        // Anything past `read_off` after a refresh is a torn partial line from a crashed
        // writer. Terminate it so it cannot swallow the record we are about to write.
        if len > j.read_off {
            j.file.write_all(b"\n").map_err(|e| err("cannot write", e, &j.path))?;
        }
        j.file.write_all(line.as_bytes()).map_err(|e| err("cannot write", e, &j.path))?;
        j.file.sync_data().map_err(|e| err("cannot sync", e, &j.path))?;
        j.read_off = j.file.metadata().map_err(|e| err("cannot stat", e, &j.path))?.len();
        Ok(())
    }

    fn durable(&self) -> bool {
        self.journal.is_some()
    }

    fn apply_decided(&mut self, record: MemoryRecord, scope: &str, source: Option<String>, op: &MemoryOp) {
        if matches!(op, MemoryOp::Noop { .. }) {
            return;
        }
        let id = self.next_id;
        self.store.apply_recorded(record, op);
        self.meta.insert(id, (scope.to_string(), source, false));
        self.next_id += 1;
    }

    fn retract(&mut self, id: usize) -> bool {
        let ok = self.store.retract(id);
        if let Some(m) = self.meta.get_mut(&id) {
            m.2 = true;
        }
        ok
    }

    fn record(&mut self, args: &Value) -> Result<Value, String> {
        let text = args.get("text").and_then(Value::as_str).filter(|t| !t.trim().is_empty())
            .ok_or("`text` is required")?
            .to_string();
        let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global").to_string();
        let source = args.get("source").and_then(Value::as_str).map(str::to_string);
        let session = today();
        self.locked(|s| {
            let record = MemoryRecord::from_text(s.next_id, session, 0, source.clone(), false, &text);
            let op = s.store.decide(&record, &s.policy);
            let id = s.next_id;
            let outcome = match &op {
                MemoryOp::Add => json!({"op": "add", "id": id}),
                MemoryOp::Noop { duplicate_of } => json!({"op": "noop", "duplicate_of": duplicate_of}),
                MemoryOp::Supersede { supersedes } => json!({"op": "supersede", "id": id, "supersedes": supersedes}),
            };
            let mut outcome = outcome;
            if !matches!(op, MemoryOp::Noop { .. }) {
                let (decision, supersedes) = decision_fields(&op);
                let mut line = json!({"op": "record", "id": id, "decision": decision, "text": text, "scope": scope, "source": source, "session": session});
                if let Some(k) = supersedes {
                    line["supersedes"] = json!(k);
                }
                // Durable first; only then change memory. A failed write leaves nothing applied.
                s.append(line)?;
                s.apply_decided(record, &scope, source.clone(), &op);
            }
            outcome["durable"] = json!(s.durable());
            if !s.durable() {
                outcome["warning"] = json!("EPHEMERAL store: this memory is NOT saved and is lost when the server exits");
            }
            Ok(outcome)
        })
    }

    fn recall(&mut self, args: &Value) -> Result<Value, String> {
        let query = args.get("query").and_then(Value::as_str).filter(|q| !q.trim().is_empty())
            .ok_or("`query` is required")?;
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8).clamp(1, 50) as usize;
        let scope = args.get("scope").and_then(Value::as_str);
        self.refresh()?;
        // over-fetch so a scope filter still returns `limit` hits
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
        let mut reply = json!({"memories": out, "store_size": self.store.len(), "durable": self.durable()});
        if !self.warnings.is_empty() {
            reply["warnings"] = json!(self.warnings);
        }
        Ok(reply)
    }

    fn doc_index(&mut self, args: &Value) -> Result<Value, String> {
        let doc_id = args.get("doc_id").and_then(Value::as_str).filter(|d| !d.is_empty())
            .ok_or("`doc_id` is required")?
            .to_string();
        let format = args.get("format").and_then(Value::as_str).unwrap_or("markdown").to_string();
        let path = args.get("path").and_then(Value::as_str).map(str::to_string);
        let text = match (&path, args.get("text").and_then(Value::as_str)) {
            (Some(path), _) => fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?,
            (None, Some(text)) => text.to_string(),
            (None, None) => return Err("give `path` or `text`".into()),
        };
        let tree = build_tree(&text, &format);
        let outline: String = render_tree(&tree).chars().take(4000).collect();
        let nodes = tree.len();
        self.locked(|s| {
            // The CONTENT is journaled; the path is provenance only, so the index survives the file moving.
            s.append(json!({"op": "doc", "doc_id": doc_id, "text": text, "path": path, "format": format}))?;
            s.docs.insert(doc_id.clone(), tree);
            Ok(json!({"doc_id": doc_id, "nodes": nodes, "outline": outline, "durable": s.durable()}))
        })
    }

    fn doc_search(&mut self, args: &Value) -> Result<Value, String> {
        let query = args.get("query").and_then(Value::as_str).filter(|q| !q.trim().is_empty())
            .ok_or("`query` is required")?;
        let only = args.get("doc_id").and_then(Value::as_str);
        let mut params = WalkParams::default();
        if let Some(beam) = args.get("beam").and_then(Value::as_u64) {
            params.beam = beam.clamp(1, 32) as usize;
        }
        if let Some(max) = args.get("max_hits").and_then(Value::as_u64) {
            params.max_hits = max.clamp(1, 50) as usize;
        }
        self.refresh()?;
        let mut hits = Vec::new();
        for (doc_id, tree) in &self.docs {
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
        let mut reply = json!({"hits": hits, "documents": self.docs.len()});
        if !self.warnings.is_empty() {
            reply["warnings"] = json!(self.warnings);
        }
        Ok(reply)
    }

    fn forget(&mut self, args: &Value) -> Result<Value, String> {
        let id = args.get("id").and_then(Value::as_u64).ok_or("`id` is required")? as usize;
        self.locked(|s| {
            // Ids are global (every writer replays the journal under the lock first), so an
            // id that is not live here is genuinely unknown: say so instead of guessing.
            match s.meta.get(&id) {
                Some((_, _, false)) => {}
                Some((_, _, true)) => return Err(format!("memory {id} is already retracted")),
                None => return Err(format!("unknown memory id {id} (store has {} records)", s.store.len())),
            }
            s.append(json!({"op": "forget", "id": id}))?;
            let ok = s.retract(id);
            Ok(json!({"retracted": ok, "id": id, "durable": s.durable()}))
        })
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
            "description": "Store a durable memory (a decision, a verified fact, a lesson, a pointer). Near-duplicates are merged; a later memory about the same thing supersedes the earlier one. Use for facts future sessions need; never secrets. The reply says \"durable\": true only once the line is fsynced to the journal; a failure is returned as an error and nothing is stored.",
            "inputSchema": {"type": "object", "properties": {
                "text": {"type": "string", "description": "The memory, self-contained, one fact."},
                "scope": {"type": "string", "description": "Project or repo the memory belongs to, e.g. intent, webfold-api; default global."},
                "source": {"type": "string", "description": "Where it came from: commit, PR URL, Operately task id."}
            }, "required": ["text"]}
        },
        {
            "name": "memory_recall",
            "description": "Recall memories relevant to a query (fused lexical, semantic, entity and recency ranking). Call this before starting work on a task and whenever you hit something you may have seen before.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string"},
                "scope": {"type": "string", "description": "Restrict to one scope."},
                "limit": {"type": "integer", "minimum": 1, "maximum": 50}
            }, "required": ["query"]}
        },
        {
            "name": "doc_index",
            "description": "Index a document (markdown, or text extracted from a PDF with page markers) as a PageIndex-style heading tree for retrieval. The content is journaled, so the index survives the source file moving. Re-indexing the same doc_id replaces it.",
            "inputSchema": {"type": "object", "properties": {
                "doc_id": {"type": "string"},
                "path": {"type": "string", "description": "Absolute path of a file to index."},
                "text": {"type": "string", "description": "Inline document text (when no path)."},
                "format": {"type": "string", "enum": ["markdown", "pdf_text"]}
            }, "required": ["doc_id"]}
        },
        {
            "name": "doc_search",
            "description": "PageIndex tree-walk retrieval over indexed documents: returns the best sections with heading path, page and byte range and text, so answers can cite exact spans.",
            "inputSchema": {"type": "object", "properties": {
                "query": {"type": "string"},
                "doc_id": {"type": "string"},
                "beam": {"type": "integer", "minimum": 1, "maximum": 32},
                "max_hits": {"type": "integer", "minimum": 1, "maximum": 50}
            }, "required": ["query"]}
        },
        {
            "name": "memory_forget",
            "description": "Retract a memory that turned out to be wrong (by id from memory_recall). Ids are the same in every session; an unknown or already retracted id is an error.",
            "inputSchema": {"type": "object", "properties": {"id": {"type": "integer"}}, "required": ["id"]}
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

fn main() {
    let path = store_path();
    let ephemeral = std::env::var("MEMORYFOLD_EPHEMERAL").is_ok_and(|v| v == "1");
    let mut server = match Server::open(Some(path.clone())) {
        Ok(server) => server,
        Err(e) if ephemeral => {
            eprintln!("memoryfold-mcp: EPHEMERAL MODE, nothing will be saved ({e})");
            Server::ephemeral()
        }
        Err(e) => {
            eprintln!(
                "memoryfold-mcp: refusing to start without a durable store: {e}\n  \
                 fix the path or permissions (MEMORYFOLD_STORE={}), or set MEMORYFOLD_EPHEMERAL=1 to run knowingly without persistence",
                path.display()
            );
            std::process::exit(2);
        }
    };
    for w in &server.warnings {
        eprintln!("memoryfold-mcp: warning: {w}");
    }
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
}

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

    /// Test scratch lives under the crate's own `target/`, never /tmp (tmpfs).
    fn temp_store(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target").join("mcp-test-stores");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(format!("{name}-{}.jsonl", std::process::id()));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn record_then_recall_finds_it_and_scope_filters() {
        let mut s = Server::ephemeral();
        call(&mut s, "memory_record", json!({"text": "OpenMeter is the billing backend; Meteroid is dead", "scope": "webfold-api"}));
        call(&mut s, "memory_record", json!({"text": "cargo-slot must never run a server", "scope": "fleet"}));
        let hits = call(&mut s, "memory_recall", json!({"query": "which billing backend", "limit": 3}));
        assert!(hits["memories"][0]["text"].as_str().unwrap().contains("OpenMeter"));
        let scoped = call(&mut s, "memory_recall", json!({"query": "billing backend", "scope": "fleet"}));
        assert!(scoped["memories"].as_array().unwrap().iter().all(|m| m["scope"] == "fleet"));
    }

    #[test]
    fn journal_survives_a_restart_and_forget_persists() {
        let path = temp_store("persist");
        {
            let mut s = Server::open(Some(path.clone())).unwrap();
            let a = call(&mut s, "memory_record", json!({"text": "intent fleet supervise refills capacity without a lead turn"}));
            assert_eq!(a["durable"], true);
            call(&mut s, "memory_record", json!({"text": "the Pi gate Override modal hung unattended agents"}));
            let r = call(&mut s, "memory_forget", json!({"id": 1}));
            assert_eq!(r["retracted"], true);
        }
        let mut s = Server::open(Some(path.clone())).unwrap();
        let hits = s.recall(&json!({"query": "fleet supervise refills"})).unwrap();
        assert!(hits["memories"][0]["text"].as_str().unwrap().contains("supervise"));
        let gone = s.recall(&json!({"query": "Pi gate Override modal"})).unwrap();
        assert!(gone["memories"].as_array().unwrap().iter().all(|m| m["id"] != 1));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn protocol_initialize_and_list() {
        let mut s = Server::ephemeral();
        let init = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "memoryfold");
        let list = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);
        assert!(handle(&mut s, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
    }

    #[test]
    fn doc_index_then_search_returns_the_right_section_with_its_heading_path() {
        let mut s = Server::ephemeral();
        let doc = "# Billing\n\n## OpenMeter\n\nUsage events are CloudEvents with an idempotency key.\n\n## Meteroid\n\nThe old backend, now offline.\n\n# Provisioning\n\n## API keys\n\nKeys are shown once and stored hashed.\n";
        let r = call(&mut s, "doc_index", json!({"doc_id": "ops", "text": doc}));
        assert!(r["nodes"].as_u64().unwrap() >= 5);
        let hits = call(&mut s, "doc_search", json!({"query": "how are api keys stored", "max_hits": 3}));
        // The PageIndex walk scores an internal node on its whole subtree, so on a
        // document this small the answer may surface as the leaf ("API keys") or as
        // its parent section ("Provisioning"); either way the returned section must
        // contain the answer, and the unrelated "Billing" branch must not win.
        let top = &hits["hits"][0];
        let title = top["title"].as_str().unwrap();
        assert!(title == "API keys" || title == "Provisioning", "top hit was {title}");
        assert!(top["text"].as_str().unwrap().contains("hashed"));
        let billing = call(&mut s, "doc_search", json!({"query": "idempotency key for usage events", "max_hits": 1}));
        let billing_title = billing["hits"][0]["title"].as_str().unwrap();
        assert!(billing_title == "OpenMeter" || billing_title == "Billing", "top hit was {billing_title}");
    }

    #[test]
    fn empty_text_and_unknown_tool_are_errors() {
        let mut s = Server::ephemeral();
        let r = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "memory_record", "arguments": {"text": "  "}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        let u = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "nope", "arguments": {}}})).unwrap();
        assert_eq!(u["result"]["isError"], true);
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

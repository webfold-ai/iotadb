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
//! Persistence is an append-only JSONL journal at `$MEMORYFOLD_STORE`
//! (default `~/.local/share/memoryfold/store.jsonl`), replayed on start, so the
//! store survives restarts and every write is one appended line. The session
//! coordinate is the day number (days since the Unix epoch), so the temporal
//! face prefers recent memories.
//!
//! Protocol: MCP over stdio, one JSON-RPC message per line. `initialize`,
//! `tools/list`, `tools/call`, `ping`; notifications are accepted silently.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use memoryfold::doctree::{render_tree, DocTree, WalkParams};
use memoryfold::{FusionModel, MemOpsPolicy, MemoryOp, MemoryRecord, MemoryStore};
use serde_json::{json, Value};

const PROTOCOL: &str = "2025-06-18";

struct Server {
    store: MemoryStore,
    fusion: FusionModel,
    policy: MemOpsPolicy,
    /// record id -> (scope, source, retracted)
    meta: HashMap<usize, (String, Option<String>, bool)>,
    journal: Option<File>,
    next_id: usize,
    docs: HashMap<String, DocTree>,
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

impl Server {
    fn open(path: Option<PathBuf>) -> Self {
        let mut server = Server {
            store: MemoryStore::from_records(Vec::new()),
            fusion: FusionModel::default(),
            policy: MemOpsPolicy::default(),
            meta: HashMap::new(),
            journal: None,
            next_id: 0,
            docs: HashMap::new(),
        };
        if let Some(path) = path {
            if let Some(dir) = path.parent() {
                let _ = fs::create_dir_all(dir);
            }
            if let Ok(file) = File::open(&path) {
                for line in BufReader::new(file).lines().map_while(Result::ok) {
                    if let Ok(entry) = serde_json::from_str::<Value>(&line) {
                        server.replay(&entry);
                    }
                }
            }
            server.journal = OpenOptions::new().create(true).append(true).open(&path).ok();
        }
        server
    }

    fn replay(&mut self, entry: &Value) {
        match entry.get("op").and_then(Value::as_str) {
            Some("record") => {
                let text = entry.get("text").and_then(Value::as_str).unwrap_or("");
                let scope = entry.get("scope").and_then(Value::as_str).unwrap_or("global");
                let source = entry.get("source").and_then(Value::as_str).map(str::to_string);
                let session = entry.get("session").and_then(Value::as_u64).unwrap_or(0) as usize;
                self.insert(text, scope, source, session);
            }
            Some("doc") => {
                let doc_id = entry.get("doc_id").and_then(Value::as_str).unwrap_or("");
                let format = entry.get("format").and_then(Value::as_str).unwrap_or("markdown");
                let text = match entry.get("path").and_then(Value::as_str) {
                    Some(path) => fs::read_to_string(path).ok(),
                    None => entry.get("text").and_then(Value::as_str).map(str::to_string),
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

    fn append(&mut self, entry: &Value) {
        if let Some(journal) = self.journal.as_mut() {
            let _ = writeln!(journal, "{entry}");
            let _ = journal.flush();
        }
    }

    fn insert(&mut self, text: &str, scope: &str, source: Option<String>, session: usize) -> (usize, MemoryOp) {
        let id = self.next_id;
        let record = MemoryRecord::from_text(id, session, 0, source.clone(), false, text);
        let op = self.store.ingest(record, &self.policy);
        if !matches!(op, MemoryOp::Noop { .. }) {
            self.meta.insert(id, (scope.to_string(), source, false));
            self.next_id += 1;
        }
        (id, op)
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
            .ok_or("`text` is required")?;
        let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global");
        let source = args.get("source").and_then(Value::as_str).map(str::to_string);
        let session = today();
        let (id, op) = self.insert(text, scope, source.clone(), session);
        let outcome = match op {
            MemoryOp::Add => json!({"op": "add", "id": id}),
            MemoryOp::Noop { duplicate_of } => json!({"op": "noop", "duplicate_of": duplicate_of}),
            MemoryOp::Supersede { supersedes } => json!({"op": "supersede", "id": id, "supersedes": supersedes}),
        };
        if !matches!(op, MemoryOp::Noop { .. }) {
            self.append(&json!({"op": "record", "text": text, "scope": scope, "source": source, "session": session}));
        }
        Ok(outcome)
    }

    fn recall(&self, args: &Value) -> Result<Value, String> {
        let query = args.get("query").and_then(Value::as_str).filter(|q| !q.trim().is_empty())
            .ok_or("`query` is required")?;
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(8).clamp(1, 50) as usize;
        let scope = args.get("scope").and_then(Value::as_str);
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
        Ok(json!({"memories": out, "store_size": self.store.len()}))
    }

    fn doc_index(&mut self, args: &Value) -> Result<Value, String> {
        let doc_id = args.get("doc_id").and_then(Value::as_str).filter(|d| !d.is_empty())
            .ok_or("`doc_id` is required")?;
        let format = args.get("format").and_then(Value::as_str).unwrap_or("markdown");
        let path = args.get("path").and_then(Value::as_str);
        let text = match (path, args.get("text").and_then(Value::as_str)) {
            (Some(path), _) => fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?,
            (None, Some(text)) => text.to_string(),
            (None, None) => return Err("give `path` or `text`".into()),
        };
        let tree = build_tree(&text, format);
        let outline: String = render_tree(&tree).chars().take(4000).collect();
        let nodes = tree.len();
        self.docs.insert(doc_id.to_string(), tree);
        let entry = match path {
            Some(path) => json!({"op": "doc", "doc_id": doc_id, "path": path, "format": format}),
            None => json!({"op": "doc", "doc_id": doc_id, "text": text, "format": format}),
        };
        self.append(&entry);
        Ok(json!({"doc_id": doc_id, "nodes": nodes, "outline": outline}))
    }

    fn doc_search(&self, args: &Value) -> Result<Value, String> {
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
        Ok(json!({"hits": hits, "documents": self.docs.len()}))
    }

    fn forget(&mut self, args: &Value) -> Result<Value, String> {
        let id = args.get("id").and_then(Value::as_u64).ok_or("`id` is required")? as usize;
        let ok = self.retract(id);
        if ok {
            self.append(&json!({"op": "forget", "id": id}));
        }
        Ok(json!({"retracted": ok, "id": id}))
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
            "description": "Store a durable memory (a decision, a verified fact, a lesson, a pointer). Near-duplicates are merged; a later memory about the same thing supersedes the earlier one. Use for facts future sessions need; never secrets.",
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
            "description": "Index a document (markdown, or text extracted from a PDF with page markers) as a PageIndex-style heading tree for retrieval. Re-indexing the same doc_id replaces it.",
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
            "description": "Retract a memory that turned out to be wrong (by id from memory_recall).",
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
    let mut server = Server::open(Some(store_path()));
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

    fn temp_store(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("memoryfold-mcp-{name}-{}.jsonl", std::process::id()));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn record_then_recall_finds_it_and_scope_filters() {
        let mut s = Server::open(None);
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
            let mut s = Server::open(Some(path.clone()));
            call(&mut s, "memory_record", json!({"text": "intent fleet supervise refills capacity without a lead turn"}));
            call(&mut s, "memory_record", json!({"text": "the Pi gate Override modal hung unattended agents"}));
            let r = call(&mut s, "memory_forget", json!({"id": 1}));
            assert_eq!(r["retracted"], true);
        }
        let s = Server::open(Some(path.clone()));
        let hits = s.recall(&json!({"query": "fleet supervise refills"})).unwrap();
        assert!(hits["memories"][0]["text"].as_str().unwrap().contains("supervise"));
        let gone = s.recall(&json!({"query": "Pi gate Override modal"})).unwrap();
        assert!(gone["memories"].as_array().unwrap().iter().all(|m| m["id"] != 1));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn protocol_initialize_and_list() {
        let mut s = Server::open(None);
        let init = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "memoryfold");
        let list = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).unwrap();
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 5);
        assert!(handle(&mut s, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).is_none());
    }

    #[test]
    fn doc_index_then_search_returns_the_right_section_with_its_heading_path() {
        let mut s = Server::open(None);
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
        let mut s = Server::open(None);
        let r = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "memory_record", "arguments": {"text": "  "}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
        let u = handle(&mut s, &json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "nope", "arguments": {}}})).unwrap();
        assert_eq!(u["result"]["isError"], true);
    }
}

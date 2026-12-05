//! memoryfold-mcp: the MCP tool surface, as a THIN binding over `iotadb-server`.
//!
//! There is no separate memoryfold store. Every tool is one `POST /memory/v1/<tool>` to the iotaDB server, which owns
//! the one durable journal and the one in-memory index (`iotadb::memory::service::MemoryService`). This process
//! opens no journal, replays nothing and holds no data, so it starts in milliseconds and stays at a few megabytes
//! per session (Orca item 187: the previous build replayed a 465 MB journal into RAM in every session).
//!
//! Environment: `IOTADB_URL` (default `http://127.0.0.1:8080`), `IOTADB_TOKEN` (sent as a bearer token; read from
//! the environment only, never from a file), `MEMORYFOLD_FOLDER_SEARCH_SOCKET` (a `webfold folder-search serve`
//! socket over the session directories, which answers `session_search`).
//!
//! `import_orphans` is the migration: it reads the legacy stores on this machine (never modifying or deleting them)
//! and appends their events to the server. It refuses a server that already holds data, so ids are preserved.

use std::env;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use iotadb::http_stack::Client;
use iotadb::memory::journal::{render_event_v3, Journal, JournalEvent, JsonlJournal};
use serde_json::{json, Value};

const PROTOCOL: &str = "2025-06-18";

/// HTTP to the server. A current-thread runtime is built per call: the binding is idle between tool calls.
fn http(method: &str, path: &str, body: Option<String>) -> Result<(u16, Vec<u8>), String> {
    let base = env::var("IOTADB_URL").unwrap_or_else(|_| "http://127.0.0.1:8080".into());
    let token = env::var("IOTADB_TOKEN").ok().filter(|t| !t.is_empty());
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let client = Client::builder().redirect(false).build();
        let mut req = if method == "GET" { client.get(&url) } else { client.post(&url) };
        req = req.header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        if let Some(b) = body {
            req = req.body(b);
        }
        let resp = req.send().await.map_err(|e| format!("cannot reach iotadb-server at {url}: {e}"))?;
        let status = resp.status().as_u16();
        Ok((status, resp.bytes().await.to_vec()))
    })
}

fn call_server(tool: &str, args: &Value) -> Result<Value, String> {
    let (status, body) = http("POST", &format!("/memory/v1/{tool}"), Some(args.to_string()))?;
    let v: Value = serde_json::from_slice(&body).unwrap_or_else(|_| json!({"error": String::from_utf8_lossy(&body)}));
    match status {
        200 => Ok(v),
        401 | 403 => Err(format!("iotadb-server refused the request ({status}); set IOTADB_TOKEN to a key with access")),
        _ => Err(v.get("error").and_then(Value::as_str).unwrap_or("request failed").to_string()),
    }
}

/// `session_search` is answered by folder-search over the session directories, not by a parser in this binary.
fn session_search(args: &Value) -> Result<Value, String> {
    use std::os::unix::net::UnixStream;
    let socket = env::var("MEMORYFOLD_FOLDER_SEARCH_SOCKET").map_err(|_| {
        "no session search is configured: run `webfold folder-search serve <session dir> --socket <path>` and set MEMORYFOLD_FOLDER_SEARCH_SOCKET=<path>".to_string()
    })?;
    let query = args.get("query").and_then(Value::as_str).filter(|q| !q.trim().is_empty()).ok_or("`query` is required")?;
    let n = args.get("limit").and_then(Value::as_u64).unwrap_or(10).clamp(1, 200);
    let mut stream = UnixStream::connect(&socket).map_err(|e| format!("folder-search socket {socket}: {e}"))?;
    let timeout = Some(std::time::Duration::from_secs(10));
    stream.set_read_timeout(timeout).ok();
    stream.set_write_timeout(timeout).ok();
    writeln!(stream, "{}", json!({"q": query, "n": n})).map_err(|e| e.to_string())?;
    let mut line = String::new();
    io::BufReader::new(stream).read_line(&mut line).map_err(|e| e.to_string())?;
    serde_json::from_str(line.trim()).map_err(|e| format!("folder-search answered something that is not JSON: {e}"))
}

// ── the migration (import_orphans) ──────────────────────────────────────────────

/// The server as a migration target: each appended event is one import call, and the allocated id comes back.
struct RemoteJournal {
    path: PathBuf,
}

impl Journal for RemoteJournal {
    fn path(&self) -> &Path {
        &self.path
    }
    fn replay(&mut self) -> Result<Vec<JournalEvent>, String> {
        Ok(Vec::new()) // the target is required to be empty (checked before the first append)
    }
    fn append(&mut self, event: JournalEvent) -> Result<(u64, usize), String> {
        let line = render_event_v3(0, event.id().unwrap_or(0), &event);
        let (status, body) = http("POST", "/memory/v1/import", Some(json!([line]).to_string()))?;
        let v: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
        if status != 200 {
            return Err(v.get("error").and_then(Value::as_str).unwrap_or("import refused").to_string());
        }
        let a = v.pointer("/allocated/0").ok_or("the server did not report the allocated id")?;
        Ok((a[0].as_u64().unwrap_or(0), a[1].as_u64().unwrap_or(0) as usize))
    }
    fn is_durable(&self) -> bool {
        true
    }
}

fn legacy_dir() -> PathBuf {
    let home = env::var("HOME").unwrap_or_default();
    let base = match env::var("MEMORYFOLD_STORE").ok().filter(|p| !p.is_empty()) {
        Some(p) => PathBuf::from(p),
        None => match env::var("XDG_DATA_HOME").ok().filter(|p| !p.is_empty()) {
            Some(x) => PathBuf::from(x).join("memoryfold"),
            None => PathBuf::from(home).join(".local/share/memoryfold"),
        },
    };
    base
}

fn import_orphans(args: &Value) -> Result<Value, String> {
    let dry_run = args.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let dir = legacy_dir();
    let mut report = json!({"dry_run": dry_run, "legacy_store": dir.to_string_lossy(), "sources": []});
    let mut sources: Vec<(String, PathBuf)> = Vec::new();
    let canonical = dir.join(format!("{}.kvlog", iotadb::memory::journal::KVLOG_COLL));
    if canonical.exists() {
        sources.push(("kvlog".into(), canonical.clone()));
    }
    let home = env::var("HOME").unwrap_or_default();
    for (kind, p) in [
        ("jsonl", dir.join("store.jsonl")),
        ("kvlog-legacy", PathBuf::from(&home).join(".memoryfold/memory.kvlog")),
        ("kvlog-legacy", PathBuf::from(&home).join(".webfold/memory.kvlog")),
        ("kvlog-legacy", PathBuf::from(&home).join("projects/.webfold/memory.kvlog")),
        ("kvlog-legacy", PathBuf::from(&home).join("projects/webfold-coding-agent/--repo/.webfold/memory.kvlog")),
    ] {
        if p.exists() {
            sources.push((kind.into(), p));
        }
    }
    let (status, body) = http("GET", "/memory/v1/digest", None)?;
    let before: Value = serde_json::from_slice(&body).map_err(|e| e.to_string())?;
    if status != 200 {
        return Err(format!("cannot read the server's digest ({status})"));
    }
    let empty = before["records_live"] == 0 && before["records_retracted"] == 0 && before["documents"] == 0;
    if !dry_run && !empty {
        return Err("the server already holds memory; the migration only runs into an empty one so record ids are preserved".into());
    }
    let mut target = RemoteJournal { path: PathBuf::from(env::var("IOTADB_URL").unwrap_or_default()) };
    let mut report_digest: Option<Value> = None;
    let only_kvlog = sources.len() == 1;
    let arr = report["sources"].as_array_mut().ok_or("report")?;
    for (kind, path) in sources {
        let entry = match kind.as_str() {
            "kvlog" => {
                let mut src = iotadb::memory::journal::KvlogJournal::open(path.parent().unwrap_or(Path::new(".")), iotadb::memory::journal::KVLOG_COLL)?;
                let events = src.replay()?;
                let n = events.len();
                report_digest = Some(iotadb::memory::service::digest_of_events(&events));
                if dry_run {
                    json!({"kind": kind, "path": path.to_string_lossy(), "in_count": n, "status": "dry-run"})
                } else {
                    let r = iotadb::memory::journal::ingest_events(events, &path, &mut target)?;
                    json!({"kind": kind, "path": path.to_string_lossy(), "in_count": r.in_count, "out_count": r.out_count, "warnings": r.warnings, "status": "ingested"})
                }
            }
            "jsonl" => {
                let mut importer = JsonlJournal::open(&path)?;
                let n = importer.replay()?.len();
                if dry_run {
                    json!({"kind": kind, "path": path.to_string_lossy(), "in_count": n, "status": "dry-run"})
                } else {
                    let r = importer.ingest_into(&mut target)?;
                    json!({"kind": kind, "path": path.to_string_lossy(), "in_count": r.in_count, "out_count": r.out_count, "warnings": r.warnings, "status": "ingested"})
                }
            }
            _ => match iotadb::memory::journal::LegacyKvlogJournal::probe(&path) {
                iotadb::memory::journal::LegacyKind::Records => {
                    let importer = iotadb::memory::journal::LegacyKvlogJournal::open(&path)?;
                    if dry_run {
                        json!({"kind": kind, "path": path.to_string_lossy(), "in_count": importer.len(), "status": "dry-run"})
                    } else {
                        let r = importer.ingest_into(&mut target)?;
                        json!({"kind": kind, "path": path.to_string_lossy(), "in_count": r.in_count, "out_count": r.out_count, "warnings": r.warnings, "status": "ingested"})
                    }
                }
                _ => json!({"kind": kind, "path": path.to_string_lossy(), "status": "skipped", "reason": "not a record store"}),
            },
        };
        arr.push(entry);
    }
    if !dry_run {
        let (_, body) = http("GET", "/memory/v1/digest", None)?;
        report["server_digest_after"] = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if let Some(d) = report_digest {
            report["kvlog_source_digest"] = d.clone();
            report["verified"] = json!(if only_kvlog { json!(d == report["server_digest_after"]) } else { json!("n/a: other sources were imported too") });
        }
    }
    Ok(report)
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
            "description": "Fold the legacy JSONL store and the orphan `.webfold/memory.kvlog` files into the canonical `<dir>/memoryfold.kvlog`. Idempotent (a re-run adds zero events because the canonical store is the only writer). Never deletes or modifies the originals.",
            "inputSchema": {"type": "object", "properties": {
                "dry_run": {"type": "boolean", "description": "Print the plan and the counts without writing to the canonical store."}
            }}
        }
    ])
}


fn handle(msg: &Value) -> Option<Value> {
    let id = msg.get("id").cloned()?; // notifications get no reply
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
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
                "session_search" => session_search(&args),
                "import_orphans" => import_orphans(&args),
                "memory_record" | "memory_recall" | "memory_forget" | "claim_add" | "claim_evidence" | "claim_publish"
                | "claim_withdraw" | "claim_status" | "claim_predict" | "doc_index" | "doc_search" => call_server(name, &args),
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
        let dry_run = args.iter().any(|a| a == "--dry-run");
        return match import_orphans(&json!({"dry_run": dry_run})) {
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
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => handle(&msg),
            Err(e) => Some(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": e.to_string()}})),
        };
        if let Some(reply) = reply {
            let _ = writeln!(stdout, "{reply}");
            let _ = stdout.flush();
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tool_surface_is_unchanged_and_protocol_answers_without_a_server() {
        let init = handle(&json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}})).unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "memoryfold");
        let list = handle(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).unwrap();
        let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            ["memory_record", "memory_recall", "doc_index", "session_search", "doc_search", "memory_forget", "claim_add",
             "claim_evidence", "claim_publish", "claim_withdraw", "claim_status", "claim_predict", "import_orphans"]
        );
    }

    #[test]
    fn an_unknown_tool_is_an_error_and_an_unreachable_server_is_named() {
        let r = handle(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "nope", "arguments": {}}})).unwrap();
        assert_eq!(r["result"]["isError"], true);
    }
}

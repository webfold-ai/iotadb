//! `landscape-mcp` — a stdio MCP server exposing one tool:
//! **`landscape_search(query, k)`**.
//!
//! Answers *"what already exists for X?"* over every repo under `~/projects`
//! plus the Claude memory notes, and returns `repo, crate, path, lines,
//! snippet, score` per hit. This is the queryable form of the ~110 lines of
//! prose memory that agents currently rebuild against.
//!
//! ## The index behind it is a tree, not a bag of windows
//!
//! The engine is `iotadb::memory::landscape_tree`: a PageIndex-shaped tree of
//! corpus → repo → crate → document section, walked top-down by
//! `iotadb::memory::doctree`'s beam walk over the same `tree_optimize` cost laws
//! `room_context_tree` already uses. Node summaries are deterministic — the
//! first sentence of the section plus the crate's `Cargo.toml` description — so
//! no LLM call is made anywhere in the request path, and duplicate git
//! worktrees and untracked scratch are excluded before they can outrank the
//! real checkout. See `src/landscape_tree.rs` for the rules and the negative
//! controls that hold them.
//!
//! Wire shape follows `citefold`'s stdio MCP server (`src/mcp.rs`); JSON is
//! rendered through `hashtrinity` via `iotadb::memory::json_compat`, so this adds no
//! serde_json dependency.
//!
//! ```text
//! cargo run --release --bin landscape-mcp            # corpus at ~/projects
//! LANDSCAPE_ROOT=/some/tree cargo run --bin landscape-mcp
//! ```
//!
//! Everything it reads is read-only. Nothing outside the configured root is
//! opened and nothing is written anywhere.

use iotadb::memory::json_compat::{
    jarr, jbool, jobj, jstr, num_to_term, parse_json, to_json, TermExt, Value,
};
use iotadb::memory::landscape_tree::{RepoTree, TreeConfig, TreeHit};
use std::io::{BufRead, Write};
use std::sync::Arc;

const PROTOCOL_VERSION: &str = "2024-11-05";
const SERVER_NAME: &str = "memoryfold-landscape";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Frontier width for the top-down walk. Wide enough that a strong match two levels
/// down is not pruned by a sibling, narrow enough that a 400-repo corpus stays a
/// sub-millisecond score pass.
const BEAM: usize = 8;

/// The tree, built off the request path.
///
/// Claude Code drops an MCP server that does not answer `initialize` in about
/// 30 s. Walking `~/projects` takes minutes, so the walk happens on a
/// background thread started at process launch: `initialize`, `ping` and
/// `tools/list` are answered from static data the instant they arrive, and a
/// query that arrives early either waits briefly for the warm-up or says
/// `index warming` rather than hanging.
struct IndexHandle {
    slot: std::sync::Mutex<Option<std::sync::Arc<RepoTree>>>,
    cond: std::sync::Condvar,
}

impl IndexHandle {
    fn new() -> Self {
        Self {
            slot: std::sync::Mutex::new(None),
            cond: std::sync::Condvar::new(),
        }
    }

    fn publish(&self, idx: RepoTree) {
        let arc = std::sync::Arc::new(idx);
        *self.slot.lock().expect("landscape tree slot poisoned") = Some(arc);
        self.cond.notify_all();
    }

    /// Ready tree, or `None` if the warm-up has not finished within
    /// `wait_ms`. Never blocks for longer than that.
    fn get(&self, wait_ms: u64) -> Option<std::sync::Arc<RepoTree>> {
        let guard = self.slot.lock().expect("landscape tree slot poisoned");
        if let Some(idx) = guard.as_ref() {
            return Some(idx.clone());
        }
        let (guard, _timed_out) = self
            .cond
            .wait_timeout(guard, std::time::Duration::from_millis(wait_ms))
            .expect("landscape tree condvar poisoned");
        guard.as_ref().cloned()
    }
}

fn cache_path(root: &std::path::Path) -> std::path::PathBuf {
    if let Ok(p) = std::env::var("LANDSCAPE_CACHE") {
        if !p.is_empty() {
            return std::path::PathBuf::from(p);
        }
    }
    if std::env::var("LANDSCAPE_NO_CACHE").as_deref() == Ok("1") {
        return std::path::PathBuf::from("/dev/null/nope");
    }
    // XDG cache, named after the corpus root so two roots do not collide.
    let base = std::env::var("XDG_CACHE_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(".cache"));
    let slug = root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "root".to_string());
    base.join("memoryfold")
        .join(format!("landscape-tree-{slug}.idxt"))
}

fn main() {
    let root = std::env::var("LANDSCAPE_ROOT")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| TreeConfig::default().root);
    let memory_dir = if std::env::var("LANDSCAPE_NO_MEMORY").as_deref() == Ok("1") {
        None
    } else {
        Some(
            std::env::var("LANDSCAPE_MEMORY")
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|_| TreeConfig::default().memory_dir.unwrap_or_default()),
        )
    };
    let config = TreeConfig {
        root: root.clone(),
        memory_dir,
        ..TreeConfig::default()
    };

    // `--dump-paths` is not part of the MCP protocol. It exists so the grep baseline can be
    // handed EXACTLY the file set this tree reads: a comparison over a different corpus is
    // not a comparison, and this is the only way to get the set without re-deriving the
    // exclusion rules in Python and letting the two drift.
    if std::env::args().any(|a| a == "--dump-paths") {
        let tree = match RepoTree::load_from(&cache_path(&root), 0) {
            Some(t) => t,
            None => RepoTree::build(&TreeConfig {
                root: root.clone(),
                memory_dir: None,
                ..TreeConfig::default()
            }),
        };
        for p in tree.indexed_paths() {
            println!("{p}");
        }
        return;
    }

    // Warm-up on a background thread. Started BEFORE the request loop so the
    // cache load and, failing that, the walk overlap the handshake.
    let handle = Arc::new(IndexHandle::new());
    {
        let handle = handle.clone();
        let config = config.clone();
        let cache = cache_path(&root);
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            if let Some(idx) = RepoTree::load_from(&cache, started.elapsed().as_millis() as u64) {
                eprintln!(
                    "landscape-mcp: warm from cache {} ({} nodes, {} repos) in {} ms",
                    cache.display(),
                    idx.stats().nodes,
                    idx.stats().repos,
                    started.elapsed().as_millis()
                );
                handle.publish(idx);
                return;
            }
            let idx = RepoTree::build(&config);
            eprintln!(
                "landscape-mcp: built {} repos, {} crates, {} files, {} nodes, {:.1} MB \
                 in {} ms (excluded {} worktree copies, {} scratch dirs)",
                idx.stats().repos,
                idx.stats().crates,
                idx.stats().files_read,
                idx.stats().nodes,
                idx.stats().corpus_mb(),
                idx.stats().build_ms,
                idx.stats().worktrees_excluded,
                idx.stats().scratch_excluded,
            );
            match idx.save_to(&cache) {
                Ok(n) => eprintln!(
                    "landscape-mcp: cached {} KB to {}",
                    n / 1024,
                    cache.display()
                ),
                Err(e) => eprintln!("landscape-mcp: cache write failed: {e}"),
            }
            handle.publish(idx);
        });
    }

    // How long a query may wait for a cold index before answering
    // "index warming". Claude's own budget is ~30 s, so stay well under it.
    let warm_wait_ms: u64 = std::env::var("LANDSCAPE_WARM_WAIT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000);

    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        // A malformed frame must not kill the server: answer with a JSON-RPC
        // parse error and keep serving.
        let request: Value = match parse_json(&line) {
            Ok(v) => v,
            Err(e) => {
                let err = jobj(vec![
                    ("jsonrpc", jstr("2.0")),
                    ("id", Value::Nb),
                    (
                        "error",
                        jobj(vec![
                            ("code", num_to_term(-32700)),
                            ("message", jstr(format!("parse error: {e}"))),
                        ]),
                    ),
                ]);
                emit(&mut stdout, &to_json(&err));
                continue;
            }
        };
        let id = request.get("id").cloned().unwrap_or(Value::Nb);
        let method = request
            .get("method")
            .and_then(TermExt::as_str)
            .unwrap_or("")
            .to_string();
        let params = request.get("params").cloned().unwrap_or(Value::Nb);

        let response = match method.as_str() {
            "initialize" => ok(id, initialize_result()),
            "notifications/initialized" | "initialized" => continue,
            "ping" => ok(id, jobj(vec![])),
            "tools/list" => ok(id, jobj(vec![("tools", jarr(vec![tool_descriptor()]))])),
            "tools/call" => {
                let name = params.get("name").and_then(TermExt::as_str).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(Value::Nb);
                match name {
                    "landscape_search" => {
                        let (text, structured) = match handle.get(warm_wait_ms) {
                            Some(idx) => call_search(&idx, &args),
                            None => warming_result(&args),
                        };
                        ok(id, call_result(&text, &structured))
                    }
                    "landscape_stats" => match handle.get(0) {
                        Some(idx) => {
                            let s = idx.stats().clone();
                            ok(id, stats_result(&s, &idx))
                        }
                        None => ok(
                            id,
                            jobj(vec![
                                ("status", jstr("warming")),
                                ("corpus_root", jstr(config.root.display().to_string())),
                            ]),
                        ),
                    },
                    other => err(id, -32601, format!("unknown tool: {other}")),
                }
            }
            "shutdown" => {
                let _ = ok(id, Value::Nb);
                break;
            }
            other => err(id, -32601, format!("unknown method: {other}")),
        };
        emit(&mut stdout, &to_json(&response));
    }
}

fn emit(out: &mut impl Write, line: &str) {
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

fn ok(id: Value, result: Value) -> Value {
    jobj(vec![
        ("jsonrpc", jstr("2.0")),
        ("id", id),
        ("result", result),
    ])
}

fn err(id: Value, code: i64, message: String) -> Value {
    jobj(vec![
        ("jsonrpc", jstr("2.0")),
        ("id", id),
        (
            "error",
            jobj(vec![
                ("code", num_to_term(code)),
                ("message", jstr(message)),
            ]),
        ),
    ])
}

fn initialize_result() -> Value {
    jobj(vec![
        ("protocolVersion", jstr(PROTOCOL_VERSION)),
        (
            "capabilities",
            jobj(vec![("tools", jobj(vec![("listChanged", jbool(false))]))]),
        ),
        (
            "serverInfo",
            jobj(vec![
                ("name", jstr(SERVER_NAME)),
                ("version", jstr(SERVER_VERSION)),
            ]),
        ),
    ])
}

fn tool_descriptor() -> Value {
    jobj(vec![
        ("name", jstr("landscape_search")),
        (
            "description",
            jstr(
                "Answer \"what already exists for X?\" across every repo on this machine. \
                 Walks a PageIndex tree of corpus → repo → crate → document section \
                 top-down. Returns `hits` (places that implement the capability: repo, \
                 crate, path, line range, snippet, the node summary the walk routed on, \
                 and BM25 score) and `notes` (what the prose memory says about it). \
                 Duplicate git worktrees and untracked scratch are excluded. Call this \
                 BEFORE building anything that sounds like it already has a home.",
            ),
        ),
        (
            "inputSchema",
            jobj(vec![
                ("type", jstr("object")),
                (
                    "properties",
                    jobj(vec![
                        (
                            "query",
                            jobj(vec![
                                ("type", jstr("string")),
                                (
                                    "description",
                                    jstr("The capability in words, e.g. \"usage metering for subscriptions\"."),
                                ),
                            ]),
                        ),
                        (
                            "k",
                            jobj(vec![
                                ("type", jstr("integer")),
                                ("description", jstr("Hits to return. Default 10.")),
                            ]),
                        ),
                    ]),
                ),
                ("required", jarr(vec![jstr("query")])),
            ]),
        ),
    ])
}

/// MCP tool-result envelope: text content for the model, structured payload for callers.
fn call_result(text: &str, structured: &Value) -> Value {
    jobj(vec![
        (
            "content",
            jarr(vec![jobj(vec![
                ("type", jstr("text")),
                ("text", jstr(text)),
            ])]),
        ),
        ("structuredContent", structured.clone()),
        ("isError", jbool(false)),
    ])
}

fn stats_result(stats: &iotadb::memory::landscape_tree::TreeStats, index: &RepoTree) -> Value {
    jobj(vec![
        ("status", jstr("ready")),
        ("shape", jstr("pageindex-tree")),
        ("repos", num_to_term(stats.repos)),
        ("crates", num_to_term(stats.crates)),
        ("files_read", num_to_term(stats.files_read)),
        ("nodes", num_to_term(stats.nodes)),
        ("bytes_read", num_to_term(stats.bytes_read)),
        (
            "corpus_mb",
            num_to_term(format!("{:.2}", stats.corpus_mb())),
        ),
        ("build_ms", num_to_term(stats.build_ms)),
        ("skipped_oversize", num_to_term(stats.skipped_oversize)),
        ("memory_files", num_to_term(stats.memory_files)),
        ("worktrees_excluded", num_to_term(stats.worktrees_excluded)),
        ("scratch_excluded", num_to_term(stats.scratch_excluded)),
        ("sections_truncated", num_to_term(stats.sections_truncated)),
        ("nodes_capped", num_to_term(stats.nodes_capped)),
        ("indexed_repos", num_to_term(index.repos().len())),
    ])
}

/// The answer to a query that arrives before the index is warm. Says so plainly
/// instead of hanging — a silent 60 s stall reads to an MCP client as a dead
/// server, which is how this whole failure started.
fn warming_result(args: &Value) -> (String, Value) {
    let query = args
        .get("query")
        .and_then(TermExt::as_str)
        .unwrap_or("")
        .to_string();
    let k = args
        .get("k")
        .and_then(TermExt::as_u64)
        .unwrap_or(10)
        .clamp(1, 100) as usize;
    let structured = jobj(vec![
        ("query", jstr(&query)),
        ("k", num_to_term(k)),
        ("count", num_to_term(0)),
        ("status", jstr("index warming")),
        (
            "hint",
            jstr("the cross-repo index is still being built; retry this call in a few seconds"),
        ),
        ("hits", jarr(vec![])),
        ("notes", jarr(vec![])),
    ]);
    (
        format!(
            "index warming: the cross-repo index is still being built, so there are no results yet \
             for \"{query}\". Retry this call in a few seconds; a warm query takes under a second."
        ),
        structured,
    )
}

/// Run `landscape_search`. Returns `(text, structured)` — MCP carries the human
/// text in `content[].text` and the machine payload in `structuredContent`.
fn call_search(index: &RepoTree, args: &Value) -> (String, Value) {
    let query = args
        .get("query")
        .and_then(TermExt::as_str)
        .unwrap_or("")
        .to_string();
    let k = args
        .get("k")
        .and_then(TermExt::as_u64)
        .unwrap_or(10)
        .clamp(1, 100) as usize;
    let beam = args
        .get("beam")
        .and_then(TermExt::as_u64)
        .unwrap_or(BEAM as u64)
        .clamp(1, 64) as usize;
    let (hits, trace) = index.search_trace(&query, k, beam);
    // Notes never compete with a repo hit for a slot: what is *said* about a capability
    // is not itself a place that implements it. One walk, then split by source.
    let notes: Vec<TreeHit> = hits.iter().filter(|h| h.memory).cloned().collect();
    let hits: Vec<TreeHit> = hits.into_iter().filter(|h| !h.memory).collect();
    let structured = jobj(vec![
        ("query", jstr(&query)),
        ("k", num_to_term(k)),
        ("count", num_to_term(hits.len())),
        ("nodes_visited", num_to_term(trace.nodes_visited)),
        ("nodes_total", num_to_term(trace.nodes_total)),
        ("hits", jarr(hits.iter().map(TreeHit::to_value).collect())),
        ("notes", jarr(notes.iter().map(TreeHit::to_value).collect())),
    ]);
    let text = if hits.is_empty() {
        format!("no existing home found for: {query}")
    } else {
        hits.iter()
            .map(|h| {
                let krate = h.krate.as_deref().unwrap_or("-");
                let snippet: String = h.snippet.chars().take(240).collect();
                format!(
                    "{repo} [{krate}] {path}:{a}-{b} (score {score:.3})\n{snippet}",
                    repo = h.repo,
                    krate = krate,
                    path = h.path,
                    a = h.lines.0,
                    b = h.lines.1,
                    score = h.score,
                    snippet = snippet.trim()
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    (text, structured)
}

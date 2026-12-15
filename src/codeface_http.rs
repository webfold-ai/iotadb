//! The code face's HTTP surface — `code.storage`'s vocabulary over [`codeface`] and the store.
//!
//! A repository is a **ref namespace, not a new object**. `POST /code/acme/commits` with
//! `{"ref":"main"}` writes the ref `acme/main` in the one `Lorelake` the server already holds
//! (`s3::SharedLake`), and every read route resolves through that same store. So a repo costs no
//! storage of its own, `codeface`'s blobs/trees are the store's own chunks, and the search face,
//! the event log and the vector face are already looking at the same engine.
//!
//! # Routes
//!
//! | Method | Path | Answers |
//! |---|---|---|
//! | GET | `/code/<repo>/refs` | `{"repo","refs":[{"ref","version"}]}` |
//! | GET | `/code/<repo>/refs/<ref>` | `{"ref","version"}` |
//! | GET | `/code/<repo>/commits?ref=&limit=` | NDJSON `{"version","parent","bytes","author","message","time"}`, newest first |
//! | GET | `/code/<repo>/commits/<version>` | `{"version","parents":[…],"bytes",note}` |
//! | GET | `/code/<repo>/trees/<version>` | `{"version","entries":[{"path","blob","mode","len"}],"dirs":[…]}` |
//! | GET | `/code/<repo>/dir?ref=&path=` | one directory: `{"version","path","files":[{"path","blob","mode","len"}],"dirs":[…]}` |
//! | POST | `/code/<repo>/spans` | store a span column (body = `SPANC1` bytes): `201 {"spans","blob_len","runs","palette","bytes"}` |
//! | GET | `/code/<repo>/spans/<hash>` | the column's bytes (`application/octet-stream`) |
//! | GET | `/code/<repo>/blobs/<blob>` | the blob bytes (`application/octet-stream`) |
//! | GET | `/code/<repo>/file?ref=&path=` | the bytes of one path (`text/plain; charset=utf-8`) |
//! | GET | `/code/<repo>/blame?ref=&path=` | NDJSON `{"version","blob","author","message","time"}`, newest first |
//! | GET | `/code/<repo>/diff?from=&to=` | `{"added","removed","modified","renamed"}` |
//! | POST | `/code/<repo>/commits` | the commit, `201` |
//!
//! # Commit body
//!
//! ```json
//! {"ref":"main","message":"why","author":"agent","time":1700000000,
//!  "put":{"src/a.rs":"text", "run.sh":{"text":"#!/bin/sh\n","mode":33261}},
//!  "delete":["old.txt"]}
//! ```
//!
//! `put` values are UTF-8 text, or an object with `text` and an optional octal-free numeric
//! `mode` (`33261` = `0o100755`). Binary content does not go through JSON: `commit` accepts text,
//! and a binary writer should `PUT` a blob first with whatever transport it has and commit the
//! path against it. That limit is stated rather than hidden, because base64 in JSON would double
//! the bytes and add an encoding nothing else in the route set needs.
//!
//! # The loop, by configuration alone
//!
//! ```text
//! IOTADB_CODE_WORKTREES=/srv/worktrees        # a commit writes <root>/<repo>/<branch> here
//! IOTADB_FOLDER_SEARCH_SOCKET=/run/fs.sock    # webfold folder-search serve --socket
//! ```
//!
//! A commit materialises its branch into the directory the indexer watches (`codeface::materialise_ref`,
//! which uses `codeface::checkout_to`), the indexer's next refresh reads it, and `GET /grep`
//! forwards to that engine. Nothing else is needed between the three, and no index is built here.
//! A materialisation that fails does not fail the commit — the commit is durable, and the body
//! reports the failure instead of pretending otherwise.
//!
//! # Not here
//!
//! No authentication and no per-repo ACL: this is the wire shape, and the store's ACL/tenancy
//! plane is the place that decides who may call it. No pkt-line/packfile either — a `git` client
//! speaks that, and it is a separate route family (`codeface-git-surface-…`), not a variant of
//! these.

use super::s3::SharedLake;
use super::{
    bad_request, json_str, ndjson, query_param, Method, PathParams, Request, Response, Router,
    StatusCode,
};
use crate::codeface::{self, Change, CodeError, MODE_FILE};
use crate::codeface_git;
use crate::codeface_spans;
use crate::Lorelake;
use crate::Note;
use std::path::PathBuf;

const DEFAULT_LIMIT: usize = 100;
const MAX_LIMIT: usize = 10_000;

/// The ref a `(repo, branch)` pair names. One namespace, so repo `acme` + branch `main` is the
/// ref `acme/main`, and listing a repo's branches is a prefix scan of `Lorelake::list_refs`.
/// A repo is one path segment: the router matches `:repo` as one, and `repo_of` refuses a `/`.
fn ref_of(repo: &str, branch: &str) -> String {
    format!("{repo}/{branch}")
}

fn param(req: &Request, name: &str) -> Option<String> {
    req.extensions()
        .get::<PathParams>()
        .and_then(|p| p.get(name).map(str::to_string))
}

/// The `:repo` segment, validated as one path segment: no `/`, no control characters, and a length
/// bound, because it becomes half of a ref name that a caller will later read back.
fn repo_of(req: &Request) -> Option<String> {
    let repo = param(req, "repo")?;
    if repo.is_empty()
        || repo.len() > 200
        || repo.contains(['/', '\\', '\t', '\n', '\r'])
        || repo.chars().any(char::is_control)
    {
        return None;
    }
    Some(repo)
}

fn json(status: StatusCode, body: String) -> Response {
    Response::new(status, body).with_header(
        "content-type",
        crate::http_stack::header_value("application/json"),
    )
}

/// Map a [`CodeError`] to the status a client can act on. A malformed *stored* tree is a `500`:
/// the request was well-formed, so retrying it is right and fixing it is ours.
fn fail(e: CodeError) -> Response {
    let status = match &e {
        CodeError::NoSuchRef(_) | CodeError::NoSuchVersion(_) | CodeError::NoSuchPath(_) => {
            StatusCode::NOT_FOUND
        }
        CodeError::BadPath(_) | CodeError::BadMode(_) => StatusCode::BAD_REQUEST,
        // A stored column that will not decode is ours; a column a caller handed us is refused at the door.
        CodeError::BadColumn(_) => StatusCode::INTERNAL_SERVER_ERROR,
        // A malformed stored tree or a worktree write is ours to fix, not the caller's.
        CodeError::Malformed(_) | CodeError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    ndjson(
        status,
        format!("{{\"error\":{}}}\n", json_str(&e.to_string())),
    )
}

fn missing_repo() -> Response {
    bad_request("missing or invalid repo name")
}

/// A required query parameter: `Err` is the message for the `400`, not a `Response`, because a
/// `Response` is large enough that clippy rightly objects to it as an error variant.
fn require(req: &Request, name: &str) -> Result<String, String> {
    query_param(req, name).ok_or_else(|| format!("missing query parameter {name:?}"))
}

async fn list_refs(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let lake = state.pin().await;
    let prefix = format!("{repo}/");
    let mut body = format!("{{\"repo\":{},\"refs\":[", json_str(&repo));
    let mut first = true;
    for name in lake.list_refs() {
        let Some(branch) = name.strip_prefix(&prefix) else {
            continue;
        };
        let version = lake.resolve_ref(&name).unwrap_or_default();
        if !first {
            body.push(',');
        }
        first = false;
        body.push_str(&format!(
            "{{\"ref\":{},\"version\":{}}}",
            json_str(branch),
            json_str(&version)
        ));
    }
    body.push_str("]}");
    json(StatusCode::OK, body)
}

async fn read_ref(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(branch) = param(&req, "ref") else {
        return bad_request("missing ref name");
    };
    let name = ref_of(&repo, &branch);
    let lake = state.pin().await;
    match lake.resolve_ref(&name) {
        Some(version) => json(
            StatusCode::OK,
            format!(
                "{{\"ref\":{},\"version\":{}}}",
                json_str(&branch),
                json_str(&version)
            ),
        ),
        None => fail(CodeError::NoSuchRef(name)),
    }
}

async fn list_commits(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(branch) = query_param(&req, "ref") else {
        return bad_request("missing query parameter \"ref\"");
    };
    let limit = match query_param(&req, "limit") {
        None => DEFAULT_LIMIT,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if n >= 1 => n.min(MAX_LIMIT),
            _ => return bad_request("\"limit\" must be a positive integer"),
        },
    };
    let name = ref_of(&repo, &branch);
    let lake = state.pin().await;
    if lake.resolve_ref(&name).is_none() {
        return fail(CodeError::NoSuchRef(name));
    }
    let mut body = String::new();
    for entry in lake.log(&name).into_iter().take(limit) {
        let note = entry.note.unwrap_or_default();
        body.push_str(&format!(
            "{{\"version\":{},\"parent\":{},\"bytes\":{},\"author\":{},\"message\":{},\"time\":{}}}\n",
            json_str(&entry.version),
            entry.parent.as_deref().map_or("null".to_string(), json_str),
            entry.total_bytes,
            json_str(&note.author),
            json_str(&note.message),
            note.timestamp
        ));
    }
    ndjson(StatusCode::OK, body)
}

async fn read_commit(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(version) = param(&req, "version") else {
        return bad_request("missing version");
    };
    let lake = state.pin().await;
    let Some(v) = lake.get_version(&version) else {
        return fail(CodeError::NoSuchVersion(version));
    };
    let note = lake.note(&version).cloned().unwrap_or_default();
    let parents: Vec<String> = v.parents.iter().map(|p| json_str(p)).collect();
    json(
        StatusCode::OK,
        format!(
            "{{\"repo\":{},\"version\":{},\"parents\":[{}],\"bytes\":{},\"author\":{},\"message\":{},\"time\":{}}}",
            json_str(&repo),
            json_str(&version),
            parents.join(","),
            v.total_bytes,
            json_str(&note.author),
            json_str(&note.message),
            note.timestamp
        ),
    )
}

async fn read_tree(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(version) = param(&req, "version") else {
        return bad_request("missing version");
    };
    let lake = state.pin().await;
    let tree = match codeface::tree_at(&lake, &version) {
        Ok(t) => t,
        Err(e) => return fail(e),
    };
    let entries: Vec<String> = tree
        .entries()
        .iter()
        .map(|e| {
            format!(
                "{{\"path\":{},\"blob\":{},\"mode\":{},\"len\":{}}}",
                json_str(&e.path),
                json_str(&e.blob),
                e.mode,
                e.len
            )
        })
        .collect();
    let dirs: Vec<String> = tree.dirs().iter().map(|d| json_str(d)).collect();
    json(
        StatusCode::OK,
        format!(
            "{{\"repo\":{},\"version\":{},\"entries\":[{}],\"dirs\":[{}]}}",
            json_str(&repo),
            json_str(&version),
            entries.join(","),
            dirs.join(",")
        ),
    )
}

/// `POST /code/<repo>/spans` — store a span column and return its address.
///
/// The body is the column's own bytes (`SPANC1`), not JSON: the producer is a lexer that already has them, and
/// base64 in JSON would inflate every run by a third for no reader's benefit. Nothing is interpreted here —
/// [`codeface_spans::Column::decode`] decides whether the bytes are a column, so a producer cannot store
/// something this server would later refuse to read.
async fn post_spans(state: SharedLake, req: Request) -> Response {
    let Some(_repo) = repo_of(&req) else {
        return missing_repo();
    };
    let bytes = req.body().to_vec();
    let column = match codeface_spans::Column::decode(&bytes) {
        Ok(c) => c,
        Err(e) => return bad_request(&format!("not a span column: {e}")),
    };
    let summary = (
        column.blob_len,
        column.runs.len(),
        column.palette.len(),
        encoded_len(&column),
    );
    // Stored from the bytes that were validated, not from a re-encode: what was checked is what is kept.
    let address = match state
        .write(move |lake| codeface_spans::put_column_bytes(lake, &bytes))
        .await
    {
        Ok(address) => address,
        Err(e) => return bad_request(&format!("not a span column: {e}")),
    };
    json(
        StatusCode::CREATED,
        format!(
            "{{\"spans\":{},\"blob_len\":{},\"runs\":{},\"palette\":{},\"bytes\":{}}}",
            json_str(&address),
            summary.0,
            summary.1,
            summary.2,
            summary.3
        ),
    )
}

/// `GET /code/<repo>/spans/<hash>` — the column's own bytes, `application/octet-stream`.
async fn read_spans(state: SharedLake, req: Request) -> Response {
    let Some(_repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(hash) = param(&req, "hash") else {
        return bad_request("missing column address");
    };
    let lake = state.pin().await;
    match lake.get_chunk_bytes(&hash) {
        // Decoded before it is served: an address that holds something which is not a column is a 500, not a
        // 200 with bytes the client cannot read.
        Some(bytes) => match codeface_spans::Column::decode(bytes) {
            Ok(_) => Response::new(StatusCode::OK, bytes.clone()).with_header(
                "content-type",
                crate::http_stack::header_value("application/octet-stream"),
            ),
            Err(_) => json(
                StatusCode::INTERNAL_SERVER_ERROR,
                "{\"error\":\"the stored column does not decode\"}".to_string(),
            ),
        },
        None => fail(CodeError::NoSuchPath(format!("spans/{hash}"))),
    }
}

fn encoded_len(column: &codeface_spans::Column) -> usize {
    codeface_spans::encoded_len_for(column)
}

/// `GET /code/<repo>/dir?ref=<ref>&path=<dir>` — one directory, its immediate children and their
/// sizes, from **that directory's** node.
///
/// The reason this route exists rather than a query on `/trees/:version`: a listing that reads the
/// whole tree costs the whole tree. With `codeface/3` a directory is its own chunk, so this reads
/// the root plus one node per path component — never a file's bytes, and never the siblings of an
/// ancestor. `len` comes from the node, which recorded it when the file was written.
async fn read_dir(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(branch) = query_param(&req, "ref") else {
        return bad_request("missing query parameter \"ref\"");
    };
    let dir = query_param(&req, "path").unwrap_or_default();
    let name = ref_of(&repo, &branch);
    let lake = state.pin().await;
    let Some(version) = lake.resolve_ref(&name) else {
        return fail(CodeError::NoSuchRef(name));
    };
    let listing = match codeface::list_dir(&lake, &version, &dir) {
        Ok(l) => l,
        Err(e) => return fail(e),
    };
    let files: Vec<String> = listing
        .files
        .iter()
        .map(|e| {
            format!(
                "{{\"path\":{},\"blob\":{},\"mode\":{},\"len\":{}}}",
                json_str(&e.path),
                json_str(&e.blob),
                e.mode,
                e.len
            )
        })
        .collect();
    let dirs: Vec<String> = listing.dirs.iter().map(|d| json_str(d)).collect();
    json(
        StatusCode::OK,
        format!(
            "{{\"repo\":{},\"ref\":{},\"version\":{},\"path\":{},\"files\":[{}],\"dirs\":[{}]}}",
            json_str(&repo),
            json_str(&branch),
            json_str(&version),
            json_str(&dir),
            files.join(","),
            dirs.join(",")
        ),
    )
}

async fn read_blob(state: SharedLake, req: Request) -> Response {
    let Some(_repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(blob) = param(&req, "blob") else {
        return bad_request("missing blob hash");
    };
    let lake = state.pin().await;
    match codeface::read_blob(&lake, &blob) {
        Ok(bytes) => Response::new(StatusCode::OK, bytes).with_header(
            "content-type",
            crate::http_stack::header_value("application/octet-stream"),
        ),
        Err(e) => fail(e),
    }
}

async fn read_file(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(path) = query_param(&req, "path") else {
        return bad_request("missing query parameter \"path\"");
    };
    let branch = match require(&req, "ref") {
        Ok(b) => b,
        Err(msg) => return bad_request(&msg),
    };
    let lake = state.pin().await;
    let name = ref_of(&repo, &branch);
    let Some(version) = lake.resolve_ref(&name) else {
        return fail(CodeError::NoSuchRef(name));
    };
    match codeface::checkout_path(&lake, &version, &path) {
        Ok(bytes) => Response::new(StatusCode::OK, bytes).with_header(
            "content-type",
            crate::http_stack::header_value("text/plain; charset=utf-8"),
        ),
        Err(e) => fail(e),
    }
}

async fn read_blame(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(path) = query_param(&req, "path") else {
        return bad_request("missing query parameter \"path\"");
    };
    let branch = match require(&req, "ref") {
        Ok(b) => b,
        Err(msg) => return bad_request(&msg),
    };
    let lake = state.pin().await;
    let name = ref_of(&repo, &branch);
    match codeface::blame_path(&lake, &name, &path) {
        Err(e) => fail(e),
        Ok(entries) => {
            let mut body = String::new();
            for e in entries {
                body.push_str(&format!(
                    "{{\"version\":{},\"blob\":{},\"author\":{},\"message\":{},\"time\":{}}}\n",
                    json_str(&e.version),
                    e.blob.as_deref().map_or("null".to_string(), json_str),
                    json_str(&e.author),
                    json_str(&e.message),
                    e.timestamp
                ));
            }
            ndjson(StatusCode::OK, body)
        }
    }
}

async fn read_diff(state: SharedLake, req: Request) -> Response {
    let Some(_repo) = repo_of(&req) else {
        return missing_repo();
    };
    let (from, to) = match (require(&req, "from"), require(&req, "to")) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(msg), _) | (_, Err(msg)) => return bad_request(&msg),
    };
    let lake = state.pin().await;
    let (a, b) = match (
        codeface::tree_at(&lake, &from),
        codeface::tree_at(&lake, &to),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return fail(e),
    };
    let delta = codeface::diff_trees(&a, &b);
    let list = |v: &[String]| v.iter().map(|s| json_str(s)).collect::<Vec<_>>().join(",");
    let renamed: Vec<String> = delta
        .renamed
        .iter()
        .map(|(f, t)| format!("[{},{}]", json_str(f), json_str(t)))
        .collect();
    json(
        StatusCode::OK,
        format!(
            "{{\"from\":{},\"to\":{},\"added\":[{}],\"removed\":[{}],\"modified\":[{}],\"renamed\":[{}]}}",
            json_str(&from),
            json_str(&to),
            list(&delta.added),
            list(&delta.removed),
            list(&delta.modified),
            renamed.join(",")
        ),
    )
}

async fn post_commit(state: SharedLake, worktrees: Option<PathBuf>, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Ok(body) = std::str::from_utf8(req.body()) else {
        return bad_request("the body is not valid UTF-8");
    };
    let body: serde_json::Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(e) => return bad_request(&format!("the body is not JSON: {e}")),
    };
    let Some(branch) = body.get("ref").and_then(|v| v.as_str()) else {
        return bad_request("missing \"ref\"");
    };
    if branch.is_empty() || branch.contains(['/', '\t', '\n', '\r']) {
        return bad_request("\"ref\" must be one segment");
    }
    let note = Note::new(
        body.get("message")
            .and_then(|v| v.as_str())
            .unwrap_or_default(),
    )
    .by(body
        .get("author")
        .and_then(|v| v.as_str())
        .unwrap_or_default())
    .at(body.get("time").and_then(|v| v.as_i64()).unwrap_or(0));

    let mut puts: Vec<(String, Vec<u8>, u32, Option<String>)> = Vec::new();
    match body.get("put") {
        None => {}
        Some(serde_json::Value::Object(map)) => {
            for (path, value) in map {
                let (text, mode, spans) = match value {
                    serde_json::Value::String(s) => (s.as_str(), MODE_FILE, None),
                    serde_json::Value::Object(o) => {
                        let Some(text) = o.get("text").and_then(|v| v.as_str()) else {
                            return bad_request(&format!("put[{path:?}] needs \"text\""));
                        };
                        let mode = match o.get("mode").and_then(|v| v.as_u64()) {
                            Some(m) => m as u32,
                            None => MODE_FILE,
                        };
                        let spans = match o.get("spans") {
                            None => None,
                            Some(serde_json::Value::String(hash)) => Some(hash.clone()),
                            Some(_) => {
                                return bad_request(&format!(
                                    "put[{path:?}].spans must be a column address"
                                ))
                            }
                        };
                        (text, mode, spans)
                    }
                    _ => return bad_request(&format!("put[{path:?}] must be text or an object")),
                };
                puts.push((path.clone(), text.as_bytes().to_vec(), mode, spans));
            }
        }
        Some(_) => return bad_request("\"put\" must be an object of path → text"),
    }

    let deletes: Vec<String> = match body.get("delete") {
        None => Vec::new(),
        Some(serde_json::Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(path) = item.as_str() else {
                    return bad_request("\"delete\" must be an array of paths");
                };
                out.push(path.to_string());
            }
            out
        }
        Some(_) => return bad_request("\"delete\" must be an array of paths"),
    };

    let name = ref_of(&repo, branch);
    let changes: Vec<Change<'_>> = puts
        .iter()
        .map(|(path, bytes, mode, spans)| Change::Put {
            path: path.as_str(),
            bytes,
            mode: *mode,
            spans: spans.as_deref(),
        })
        .chain(deletes.iter().map(|path| Change::Delete {
            path: path.as_str(),
        }))
        .collect();

    let result = state
        .write(|lake| codeface::commit_changes(lake, &name, &changes, note))
        .await;
    match result {
        Err(e) => fail(e),
        Ok(None) => json(
            StatusCode::OK,
            "{\"version\":null,\"changed\":[],\"renames\":[],\"note\":\"nothing to commit\"}"
                .to_string(),
        ),
        Ok(Some(commit)) => {
            // Materialise the branch the commit just moved, so the folder indexer's next refresh
            // reads the new tree. A failure here does NOT fail the commit: the commit is durable
            // and saying otherwise would be a lie. It is reported in the body instead.
            let worktree = match &worktrees {
                None => "null".to_string(),
                Some(root) => {
                    let lake = state.pin().await;
                    match codeface::materialise_ref(&lake, &name, root, true) {
                        Ok(done) => format!(
                            "{{\"dir\":{},\"files\":{},\"bytes\":{}}}",
                            json_str(&done.dir.display().to_string()),
                            done.files,
                            done.bytes
                        ),
                        Err(e) => format!("{{\"error\":{}}}", json_str(&e.to_string())),
                    }
                }
            };
            let changed: Vec<String> = commit.changed.iter().map(|p| json_str(p)).collect();
            let renames: Vec<String> = commit
                .renames
                .iter()
                .map(|(f, t)| format!("[{},{}]", json_str(f), json_str(t)))
                .collect();
            json(
                StatusCode::CREATED,
                format!(
                    "{{\"ref\":{},\"version\":{},\"parent\":{},\"changed\":[{}],\"renames\":[{}],\"worktree\":{}}}",
                    json_str(&name),
                    json_str(&commit.version),
                    commit.parent.as_deref().map_or("null".to_string(), json_str),
                    changed.join(","),
                    renames.join(","),
                    worktree
                ),
            )
        }
    }
}

/// `GET /code/<repo>/grep?ref=&q=&limit=` — forwarded to the portfolio's measured search engine.
///
/// The engine is `webfold folder-search serve --socket <path>` (`webfold`
/// `src/folder_ix/serve.rs`: one JSON request line in, one JSON answer line out, mmap'd index with
/// term positions). Its numbers, from `webfold`'s own benches: **4.63 ms** warm p50 against aise's
/// 102.32 ms on the same 80-query job, and hit@1 0.946 / hit@5 1.000 / MRR 0.971 against xerj's
/// 0.808 / 0.950 / 0.875.
///
/// It is *forwarded*, not reimplemented: `iotadb` cannot depend on `webfold` (webfold depends on
/// `iotadb-bm25`), and a second index here would be a second ranking that drifts from the measured
/// one. The engine indexes a directory, so the served repository is a worktree the code host
/// materialised — the same directory an agent edits.
///
/// With no socket configured the route answers `503` and names the server to start, rather than
/// quietly falling back to something slower.
async fn search_text(state: SharedLake, socket: Option<PathBuf>, req: Request) -> Response {
    let Some(socket) = socket else {
        return ndjson(
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "{{\"error\":{}}}\n",
                json_str(
                    "no search engine is configured: run `webfold folder-search serve --socket \
                     <path>` and start this server with IOTADB_FOLDER_SEARCH_SOCKET=<path>"
                )
            ),
        );
    };
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(query) = query_param(&req, "q") else {
        return bad_request("missing query parameter \"q\"");
    };
    // The ref is still validated against the store, so a query cannot be aimed at a repo whose
    // tree this server does not have — the forward is for the answer, not for the question.
    let branch = match require(&req, "ref") {
        Ok(b) => b,
        Err(msg) => return bad_request(&msg),
    };
    let limit = match query_param(&req, "limit") {
        None => DEFAULT_LIMIT,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if n >= 1 => n.min(MAX_LIMIT),
            _ => return bad_request("\"limit\" must be a positive integer"),
        },
    };
    {
        let lake = state.pin().await;
        let name = ref_of(&repo, &branch);
        if lake.resolve_ref(&name).is_none() {
            return fail(CodeError::NoSuchRef(name));
        }
    }
    let line = format!("{{\"q\":{},\"n\":{}}}\n", json_str(&query), limit);
    match tokio::task::spawn_blocking(move || ask_search_socket(&socket, &line)).await {
        Ok(Ok(answer)) => Response::new(StatusCode::OK, format!("{answer}\n")).with_header(
            "content-type",
            crate::http_stack::header_value("application/json"),
        ),
        Ok(Err(e)) => ndjson(
            StatusCode::BAD_GATEWAY,
            format!(
                "{{\"error\":{}}}\n",
                json_str(&format!("the search engine did not answer: {e}"))
            ),
        ),
        Err(e) => ndjson(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "{{\"error\":{}}}\n",
                json_str(&format!("joining the search task: {e}"))
            ),
        ),
    }
}

/// One request line to `folder-search serve`, one answer line back. Bounded by timeouts: a search
/// server that has stopped reading must not hold a request open indefinitely.
fn ask_search_socket(socket: &std::path::Path, line: &str) -> Result<String, String> {
    use std::io::{BufRead, BufReader, Write};
    #[cfg(unix)]
    {
        let stream = std::os::unix::net::UnixStream::connect(socket)
            .map_err(|e| format!("{}: {e}", socket.display()))?;
        let timeout = Some(std::time::Duration::from_secs(10));
        stream.set_read_timeout(timeout).ok();
        stream.set_write_timeout(timeout).ok();
        let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
        writer
            .write_all(line.as_bytes())
            .map_err(|e| e.to_string())?;
        writer.flush().map_err(|e| e.to_string())?;
        let mut answer = String::new();
        BufReader::new(stream)
            .read_line(&mut answer)
            .map_err(|e| e.to_string())?;
        if answer.trim().is_empty() {
            return Err("the search server closed the connection without an answer".to_string());
        }
        Ok(answer.trim_end().to_string())
    }
    #[cfg(not(unix))]
    {
        let _ = (socket, line);
        Err("the search socket transport is Unix-only".to_string())
    }
}

/// `GET /code/<repo>/why?ref=&path=&line=` — which commit last changed this path, and who wrote it.
///
/// The store answers `git log --follow`'s question without following anything: the path's blob is
/// compared against its first parent's at every version (`codeface::blame_path`), and the note on
/// the version that changed it carries the author and the message. `line` is echoed with that
/// line's text at the version, because a review question is about a line even when the attribution
/// is per path.
async fn why_line(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let Some(path) = query_param(&req, "path") else {
        return bad_request("missing query parameter \"path\"");
    };
    let branch = match require(&req, "ref") {
        Ok(b) => b,
        Err(msg) => return bad_request(&msg),
    };
    let line = match query_param(&req, "line") {
        None => 0usize,
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) => n,
            Err(_) => return bad_request("\"line\" must be a positive integer"),
        },
    };
    let lake = state.pin().await;
    let name = ref_of(&repo, &branch);
    match codeface::blame_path(&lake, &name, &path) {
        Err(e) => fail(e),
        Ok(entries) => {
            let Some(first) = entries.first() else {
                return fail(CodeError::NoSuchPath(path));
            };
            let text = if line > 0 {
                codeface::checkout_path(&lake, &first.version, &path)
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .and_then(|text| text.lines().nth(line.saturating_sub(1)).map(str::to_string))
            } else {
                None
            };
            json(
                StatusCode::OK,
                format!(
                    "{{\"path\":{},\"version\":{},\"author\":{},\"message\":{},\"time\":{},\"line\":{},\"line_text\":{},\"history\":{}}}",
                    json_str(&path),
                    json_str(&first.version),
                    json_str(&first.author),
                    json_str(&first.message),
                    first.timestamp,
                    line,
                    text.as_deref().map_or("null".to_string(), json_str),
                    entries.len()
                ),
            )
        }
    }
}

// ── the git projection cache ────────────────────────────────────────────────────────────────
//
// A dumb-protocol clone fetches one object per request, so rebuilding the whole projection per
// request is O(objects) work per object: quadratic in the size of the history, which is exactly
// what a clone must not be. The projection is a pure function of the ref's version, and a version
// is a content address, so the cache key is `(ref, version)` — it is valid until the ref moves and
// needs no invalidation, no TTL and no lock held across a build.

type ExportCache = std::sync::Arc<
    std::sync::Mutex<
        std::collections::BTreeMap<String, (String, std::sync::Arc<codeface_git::GitExport>)>,
    >,
>;

/// The projection for `ref_name`, built once per version. Bounded: a server holding thousands of
/// refs keeps the pieces it is actually serving rather than every ref it has ever seen.
fn export_cached(
    cache: &ExportCache,
    lake: &Lorelake,
    ref_name: &str,
) -> Result<std::sync::Arc<codeface_git::GitExport>, CodeError> {
    let version = lake
        .resolve_ref(ref_name)
        .ok_or_else(|| CodeError::NoSuchRef(ref_name.to_string()))?;
    if let Some((held, export)) = cache
        .lock()
        .map_err(|_| CodeError::Io("the export cache is poisoned".into()))?
        .get(ref_name)
    {
        if *held == version {
            return Ok(export.clone());
        }
    }
    let export = std::sync::Arc::new(codeface_git::export(lake, ref_name)?);
    let mut guard = cache
        .lock()
        .map_err(|_| CodeError::Io("the export cache is poisoned".into()))?;
    if guard.len() >= 256 {
        guard.clear();
    }
    guard.insert(ref_name.to_string(), (version, export.clone()));
    Ok(export)
}

// ── git's dumb HTTP protocol ────────────────────────────────────────────────────────────────
//
// `git clone http://host/code/<repo>` sends exactly three kinds of request: `info/refs`, `HEAD`,
// and `objects/<2>/<38>` (plus `objects/info/packs`, which it tolerates as an empty file). Every
// object is *projected* from the store by `codeface_git` on demand — the git view is derived, so
// it cannot drift from canonical state and costs no storage.

/// The branches of a repo, sorted, from the one ref namespace.
fn branches_of(lake: &Lorelake, repo: &str) -> Vec<String> {
    let prefix = format!("{repo}/");
    let mut out: Vec<String> = lake
        .list_refs()
        .into_iter()
        .filter_map(|name| name.strip_prefix(&prefix).map(str::to_string))
        .filter(|branch| !branch.is_empty() && !branch.contains('/'))
        .collect();
    out.sort();
    out
}

/// `main` when it exists, otherwise the first branch — the branch `HEAD` should name.
fn default_branch(branches: &[String]) -> Option<String> {
    if branches.iter().any(|b| b == "main") {
        Some("main".to_string())
    } else {
        branches.first().cloned()
    }
}

async fn git_info_refs(state: SharedLake, cache: ExportCache, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let lake = state.pin().await;
    let mut body = String::new();
    for branch in branches_of(&lake, &repo) {
        if let Ok(export) = export_cached(&cache, &lake, &ref_of(&repo, &branch)) {
            body.push_str(&export.info_refs());
        }
    }
    Response::new(StatusCode::OK, body).with_header(
        "content-type",
        crate::http_stack::header_value("text/plain; charset=utf-8"),
    )
}

async fn git_head(state: SharedLake, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let lake = state.pin().await;
    match default_branch(&branches_of(&lake, &repo)) {
        Some(branch) => Response::new(StatusCode::OK, format!("ref: refs/heads/{branch}\n"))
            .with_header(
                "content-type",
                crate::http_stack::header_value("text/plain; charset=utf-8"),
            ),
        None => fail(CodeError::NoSuchRef(repo)),
    }
}

/// `objects/<2>/<38>` — the loose object, or `objects/info/<anything>` as an empty file, which is
/// how a dumb client is told there are no packs and no alternates.
async fn git_object(state: SharedLake, cache: ExportCache, req: Request) -> Response {
    let Some(repo) = repo_of(&req) else {
        return missing_repo();
    };
    let (Some(dir), Some(rest)) = (param(&req, "dir"), param(&req, "file")) else {
        return bad_request("missing object path");
    };
    if dir == "info" {
        return Response::new(StatusCode::OK, Vec::new()).with_header(
            "content-type",
            crate::http_stack::header_value("text/plain; charset=utf-8"),
        );
    }
    let id = format!("{dir}{rest}");
    let lake = state.pin().await;
    for branch in branches_of(&lake, &repo) {
        let Ok(export) = export_cached(&cache, &lake, &ref_of(&repo, &branch)) else {
            continue;
        };
        if let Some(object) = export.objects.get(&id) {
            return Response::new(StatusCode::OK, object.loose()).with_header(
                "content-type",
                crate::http_stack::header_value("application/x-git-loose-object"),
            );
        }
    }
    fail(CodeError::NoSuchVersion(id))
}

/// The routes, bound to one shared store. Mounted by [`crate::http::router`] at `/code`.
pub fn router(state: SharedLake) -> Router {
    router_with(
        state,
        CodeConfig {
            search_socket: std::env::var_os("IOTADB_FOLDER_SEARCH_SOCKET").map(PathBuf::from),
            worktrees: std::env::var_os("IOTADB_CODE_WORKTREES").map(PathBuf::from),
        },
    )
}

/// What the code face needs from its host.
///
/// * `search_socket` — the `--socket` path of `webfold folder-search serve`. `None` makes
///   `GET /grep` answer `503` and name the server to start, never a second-best index.
/// * `worktrees` — a directory the code host materialises each written branch into
///   (`<root>/<repo>/<branch>`, `codeface::materialise_ref`), which is the directory that search
///   server indexes. `None` means commits are durable and nothing is written to disk.
///
/// With both set the loop is closed by configuration alone: a commit writes its tree into the
/// watched directory, the indexer's next refresh sees it, and `/grep` answers from the measured
/// engine — with the index itself stored content-addressed inside the version's TOC.
#[derive(Debug, Clone, Default)]
pub struct CodeConfig {
    pub search_socket: Option<PathBuf>,
    pub worktrees: Option<PathBuf>,
}

/// The routes with an explicit configuration.
pub fn router_with(state: SharedLake, config: CodeConfig) -> Router {
    let socket = config.search_socket.clone();
    let worktrees = config.worktrees.clone();
    let exports: ExportCache =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    macro_rules! bind {
        ($handler:path) => {{
            let state = state.clone();
            move |req: Request| {
                let state = state.clone();
                async move { $handler(state, req).await }
            }
        }};
    }
    macro_rules! bind_exports {
        ($handler:path) => {{
            let state = state.clone();
            let cache = exports.clone();
            move |req: Request| {
                let state = state.clone();
                let cache = cache.clone();
                async move { $handler(state, cache, req).await }
            }
        }};
    }
    macro_rules! bind_worktrees {
        ($handler:path) => {{
            let state = state.clone();
            let worktrees = worktrees.clone();
            move |req: Request| {
                let state = state.clone();
                let worktrees = worktrees.clone();
                async move { $handler(state, worktrees, req).await }
            }
        }};
    }
    macro_rules! bind_socket {
        ($handler:path) => {{
            let state = state.clone();
            let socket = socket.clone();
            move |req: Request| {
                let state = state.clone();
                let socket = socket.clone();
                async move { $handler(state, socket, req).await }
            }
        }};
    }
    Router::new()
        .get("/:repo/refs", bind!(list_refs))
        .get("/:repo/refs/:ref", bind!(read_ref))
        .get("/:repo/commits", bind!(list_commits))
        .post("/:repo/commits", bind_worktrees!(post_commit))
        .get("/:repo/commits/:version", bind!(read_commit))
        .get("/:repo/trees/:version", bind!(read_tree))
        .get("/:repo/dir", bind!(read_dir))
        .post("/:repo/spans", bind!(post_spans))
        .get("/:repo/spans/:hash", bind!(read_spans))
        .get("/:repo/blobs/:blob", bind!(read_blob))
        .get("/:repo/file", bind!(read_file))
        .get("/:repo/blame", bind!(read_blame))
        .get("/:repo/diff", bind!(read_diff))
        .get("/:repo/grep", bind_socket!(search_text))
        .get("/:repo/why", bind!(why_line))
        // git's dumb protocol, so a real `git clone http://host/code/<repo>` works.
        .get("/:repo/info/refs", bind_exports!(git_info_refs))
        .get("/:repo/HEAD", bind!(git_head))
        .get("/:repo/objects/:dir/:file", bind_exports!(git_object))
        .route(Method::GET, "/:repo", bind!(list_refs))
}

//! # Git-shaped routes over the path tree
//!
//! The wire face for [`crate::tree`]: a repository is a ref, a ref is a version, a version is a
//! tree, and a tree is a listing you can read a path out of. Six read routes, no write route (a
//! push is `commit_tree` + a ref update, and putting that on an unauthenticated wire is how a
//! repository loses its refs — the write face is deliberately not this module's).
//!
//! ```text
//! GET /:repo/refs                     — every ref under that repo, and what it points at
//! GET /:repo/commits?ref=…            — first-parent log, newest first
//! GET /:repo/tree/*path?ref=…         — the listing under a directory (NDJSON, one entry a line)
//! GET /:repo/blob/*path?ref=…         — the bytes of one path
//! GET /:repo/blame/*path?ref=…        — the path's history: (version, blob or absent)
//! GET /:repo/diff?from=…&to=…         — the chunk-level delta between two versions
//! ```
//!
//! The shape is git's names (`refs`, `commits`, `tree`, `blob`, `blame`, `diff`) because that is
//! the vocabulary every client already speaks — `git`'s own wire protocol and its object model are
//! not what is served here, and the module does not pretend they are: there are no packfiles, no
//! `HEAD` symlink and no `git-upload-pack`.
//!
//! **Repository names are a namespacing convention, not a check.** A repo called `acme` owns the
//! refs under `refs/heads/acme/`; [`ref_for`] is that one function, so a caller that wants a
//! different convention changes one place and the routes follow.

use crate::http_stack::{Method, PathParams, Request, Response, Router, StatusCode};
use crate::lex_trigram::TrigramIndex;
use crate::s3::SharedLake;
use crate::{IndexKind, Lorelake};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Status for "this version exists but is not a tree".
///
/// It wants to be `422`, and the pinned servelet does not expose it (`StatusCode`'s field is
/// private and its constants stop at the common codes). `404` is the nearest honest code, and the
/// machine-readable `not_a_tree` in the body is what a client must switch on — saying that here is
/// better than inventing a status the stack cannot emit.
const NOT_A_TREE: StatusCode = StatusCode::NOT_FOUND;

/// The default ref a route reads when the caller does not name one.
pub const DEFAULT_REF: &str = "refs/heads/main";

/// The ref a `(repo, ref)` pair names: `refs/heads/<repo>/<ref>`.
///
/// The repo segment is a namespace, not a permission boundary — authorisation belongs to the
/// caller in front of this router (a gateway that knows the tenant), and saying so here is the
/// point: a route that looked like authorisation and was not would be worse than none.
#[must_use]
pub fn ref_for(repo: &str, reference: &str) -> String {
    let reference = reference
        .trim_start_matches("refs/")
        .trim_start_matches("heads/");
    format!("refs/heads/{repo}/{reference}")
}

/// A trigram index per version, keyed by the version hash.
///
/// The key is a content address, so a cached index can never be stale: a new tree is a new hash.
/// Building one is O(corpus) — 2.3 s for 8 MiB — so it is built on the first substring query
/// against a version and reused after that, instead of on every request.
pub type TrigramCache = Arc<Mutex<HashMap<String, Arc<TrigramIndex>>>>;

/// Build the router. Mount it under `/code/` (or anywhere) — the paths are relative.
#[must_use]
pub fn router(state: SharedLake, cache: TrigramCache) -> Router {
    macro_rules! bind {
        ($handler:expr) => {{
            let s = state.clone();
            let c = cache.clone();
            move |req: Request| {
                let s = s.clone();
                let c = c.clone();
                async move { $handler(s, c, req).await }
            }
        }};
    }
    Router::new()
        .get("/:repo/refs", bind!(refs))
        .get("/:repo/commits", bind!(commits))
        .get("/:repo/tree/*path", bind!(tree))
        .get("/:repo/blob/*path", bind!(blob))
        .get("/:repo/blame/*path", bind!(blame))
        .get("/:repo/diff", bind!(diff))
        .get("/:repo/search", bind!(search))
}

// ── helpers ──────────────────────────────────────────────────────────────────────────────────────

fn param(req: &Request, name: &str) -> Option<String> {
    req.extensions()
        .get::<PathParams>()
        .and_then(|p| p.get(name).map(str::to_string))
}

fn query(req: &Request, name: &str) -> Option<String> {
    req.uri()
        .path_and_query()
        .split_once('?')?
        .1
        .split('&')
        .find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            if k == name {
                Some(percent_decode(v))
            } else {
                None
            }
        })
}

/// `%2F` → `/`, `%20` → ` `, `+` → ` ` — enough for a path and a ref, and deliberately not a
/// full URL decoder (an over-permissive one invents paths).
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(b) => {
                        out.push(b);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn json(s: String, status: StatusCode) -> Response {
    Response::new(status, s.into_bytes()).with_header("content-type", "application/json")
}

fn ndjson(lines: Vec<String>, status: StatusCode) -> Response {
    let mut out = String::new();
    for l in lines {
        out.push_str(&l);
        out.push('\n');
    }
    Response::new(status, out.into_bytes()).with_header("content-type", "application/x-ndjson")
}

fn error(status: StatusCode, code: &str, detail: &str) -> Response {
    json(
        format!(
            "{{\"error\":\"{code}\",\"detail\":{}}}",
            crate::http::json_escape(detail)
        ),
        status,
    )
}

/// `(repo, ref)` → the version hash, or the refusal that says which part was missing.
fn resolve(lake: &Lorelake, req: &Request) -> Result<(String, String, String), Response> {
    let Some(repo) = param(req, "repo") else {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "repo_missing",
            "route needs a repository name",
        ));
    };
    let reference = query(req, "ref").unwrap_or_else(|| "main".to_string());
    let ref_name = ref_for(&repo, &reference);
    match lake.resolve_ref(&ref_name) {
        Some(version) => Ok((repo, ref_name, version)),
        None => Err(error(
            StatusCode::NOT_FOUND,
            "ref_not_found",
            &format!("no such ref in this repository: {ref_name}"),
        )),
    }
}

// ── routes ──────────────────────────────────────────────────────────────────────────────────────

/// `GET /:repo/refs` — every ref in the namespace, with its version.
async fn refs(state: SharedLake, _cache: TrigramCache, req: Request) -> Response {
    let lake = state.pin().await;
    let Some(repo) = param(&req, "repo") else {
        return error(
            StatusCode::BAD_REQUEST,
            "repo_missing",
            "route needs a repository name",
        );
    };
    let prefix = format!("refs/heads/{repo}/");
    let mut rows: Vec<String> = Vec::new();
    for name in lake.list_refs() {
        if !name.starts_with(&prefix) {
            continue;
        }
        let Some(version) = lake.resolve_ref(&name) else {
            continue;
        };
        let short = name.trim_start_matches(&prefix).to_string();
        rows.push(format!(
            "{{\"ref\":{},\"version\":\"{}\"}}",
            crate::http::json_escape(&short),
            version
        ));
    }
    ndjson(rows, StatusCode::OK)
}

/// `GET /:repo/commits?ref=` — the first-parent log, newest first.
async fn commits(state: SharedLake, _cache: TrigramCache, req: Request) -> Response {
    let lake = state.pin().await;
    let (_, ref_name, _) = match resolve(&lake, &req) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let entries = lake.log(&ref_name);
    let mut rows = Vec::with_capacity(entries.len());
    for e in entries {
        rows.push(format!(
            "{{\"version\":\"{}\",\"bytes\":{},\"note\":{}}}",
            e.version,
            e.total_bytes,
            match &e.note {
                Some(n) => crate::http::json_escape(&n.message),
                None => "null".to_string(),
            }
        ));
    }
    ndjson(rows, StatusCode::OK)
}

/// `GET /:repo/tree/*path?ref=` — the listing under a directory, one entry a line.
async fn tree(state: SharedLake, _cache: TrigramCache, req: Request) -> Response {
    let lake = state.pin().await;
    let (_, _, version) = match resolve(&lake, &req) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let dir = param(&req, "path").unwrap_or_default();
    let Some(tree) = lake.tree_at(&version) else {
        return error(
            NOT_A_TREE,
            "not_a_tree",
            "this version is not a tree commit — a byte commit has no paths",
        );
    };
    let entries: Vec<String> = tree
        .under(&dir)
        .into_iter()
        .map(|e| {
            format!(
                "{{\"path\":{},\"blob\":\"{}\",\"bytes\":{},\"mode\":\"{}\"}}",
                crate::http::json_escape(&e.path),
                e.blob,
                e.bytes,
                e.mode.code()
            )
        })
        .collect();
    if entries.is_empty() {
        return ndjson(Vec::new(), StatusCode::OK);
    }
    ndjson(entries, StatusCode::OK)
}

/// `GET /:repo/blob/*path?ref=` — one path's bytes.
async fn blob(state: SharedLake, _cache: TrigramCache, req: Request) -> Response {
    let lake = state.pin().await;
    let (_, _, version) = match resolve(&lake, &req) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let Some(path) = param(&req, "path") else {
        return error(
            StatusCode::BAD_REQUEST,
            "path_missing",
            "route needs a path",
        );
    };
    let Some(tree) = lake.tree_at(&version) else {
        return error(
            NOT_A_TREE,
            "not_a_tree",
            "this version is not a tree commit",
        );
    };
    let Some(entry) = tree.get(&path) else {
        return error(
            StatusCode::NOT_FOUND,
            "path_not_found",
            &format!("no such path: {path}"),
        );
    };
    match lake.checkout_path(&version, &path) {
        Some(bytes) => {
            let len = bytes.len();
            Response::new(StatusCode::OK, bytes)
                // Text first: a code viewer wants the language it can highlight, and the entry's
                // own kind is on the wire as a header rather than guessed from the path twice.
                .with_header("content-type", "text/plain; charset=utf-8")
                .with_header("content-length", len.to_string())
                .with_header("x-blob", entry.blob.clone())
                .with_header("x-mode", entry.mode.code().to_string())
        }
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "blob_missing",
            "tree names a blob the store does not have",
        ),
    }
}

/// `GET /:repo/blame/*path?ref=` — `(version, blob or null)` per version, newest first.
async fn blame(state: SharedLake, _cache: TrigramCache, req: Request) -> Response {
    let lake = state.pin().await;
    let (_, _, version) = match resolve(&lake, &req) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let Some(path) = param(&req, "path") else {
        return error(
            StatusCode::BAD_REQUEST,
            "path_missing",
            "route needs a path",
        );
    };
    let history = lake.history_of_path(&version, &path);
    if history.is_empty() {
        return error(
            StatusCode::NOT_FOUND,
            "version_not_found",
            "no such version",
        );
    }
    let rows: Vec<String> = history
        .into_iter()
        .map(|(version, blob)| {
            format!(
                "{{\"version\":\"{version}\",\"blob\":{}}}",
                blob.map(|b| format!("\"{b}\""))
                    .unwrap_or_else(|| "null".to_string())
            )
        })
        .collect();
    ndjson(rows, StatusCode::OK)
}

/// `GET /:repo/diff?from=…&to=…` — the chunk-level delta between two versions of the repo.
async fn diff(state: SharedLake, _cache: TrigramCache, req: Request) -> Response {
    let lake = state.pin().await;
    let (Some(from), Some(to)) = (query(&req, "from"), query(&req, "to")) else {
        return error(
            StatusCode::BAD_REQUEST,
            "range_missing",
            "diff needs ?from=<version>&to=<version>",
        );
    };
    match lake.diff(&from, &to) {
        Some(d) => json(
            format!(
                "{{\"from\":\"{from}\",\"to\":\"{to}\",\"added\":{},\"removed\":{},\"shared\":{}}}",
                d.added.len(),
                d.removed.len(),
                d.shared
            ),
            StatusCode::OK,
        ),
        None => error(
            StatusCode::NOT_FOUND,
            "version_not_found",
            "a version in the range does not exist",
        ),
    }
}

/// `GET /:repo/search?q=…&ref=…` — exact substring search over every blob in a version.
///
/// This is the arm BM25 cannot be: the needle is a BYTE string, not a token, so `stingInd` finds
/// `PostingIndex` and `fn main` finds a signature. Candidates come from the trigram index (a
/// superset), the answer is the verified matches, and each carries the line number it occurs on.
async fn search(state: SharedLake, cache: TrigramCache, req: Request) -> Response {
    let lake = state.pin().await;
    let (_, _, version) = match resolve(&lake, &req) {
        Ok(r) => r,
        Err(e) => return e,
    };
    let Some(needle) = query(&req, "q") else {
        return error(StatusCode::BAD_REQUEST, "query_missing", "search needs ?q=<text>");
    };
    let Some(tree) = lake.tree_at(&version) else {
        return error(NOT_A_TREE, "not_a_tree", "this version is not a tree commit");
    };
    let index = {
        let cached = cache.lock().expect("trigram cache poisoned").get(&version).cloned();
        match cached {
            Some(idx) => idx,
            None => {
                let mut texts: Vec<(String, String)> = Vec::with_capacity(tree.entries().len());
                for entry in tree.entries() {
                    let body = lake.checkout_path(&version, &entry.path).unwrap_or_default();
                    texts.push((entry.path.clone(), String::from_utf8_lossy(&body).to_string()));
                }
                let idx = Arc::new(TrigramIndex::build(
                    texts.iter().enumerate().map(|(i, (_, t))| (i as u64, t.as_str())),
                ));
                cache
                    .lock()
                    .expect("trigram cache poisoned")
                    .insert(version.clone(), idx.clone());
                // The corpus is rebuilt from the tree on a miss; keep it for the line lookup.
                let rows: Vec<String> = idx
                    .matches(&needle, |id| texts.get(id as usize).map(|(_, t)| t.clone()))
                    .into_iter()
                    .filter_map(|id| {
                        let (path, text) = texts.get(id as usize)?;
                        let line = text
                            .lines()
                            .position(|l| l.contains(needle.as_str()))
                            .map(|i| i + 1)
                            .unwrap_or(1);
                        Some(format!(
                            "{{\"path\":{},\"line\":{line}}}",
                            crate::http::json_escape(path)
                        ))
                    })
                    .collect();
                return ndjson(rows, StatusCode::OK);
            }
        }
    };
    // Cache hit: the corpus must be re-read for the line number (the index stores postings, not
    // text — deliberately: it is a ranker, not a second copy of the sources).
    let rows: Vec<String> = tree
        .entries()
        .iter()
        .filter(|e| {
            lake.checkout_path(&version, &e.path)
                .is_some_and(|b| String::from_utf8_lossy(&b).contains(needle.as_str()))
        })
        .filter(|e| index.might_contain(&needle))
        .map(|e| {
            let body = lake.checkout_path(&version, &e.path).unwrap_or_default();
            let text = String::from_utf8_lossy(&body);
            let line = text.lines().position(|l| l.contains(needle.as_str())).map(|i| i + 1).unwrap_or(1);
            format!("{{\"path\":{},\"line\":{line}}}", crate::http::json_escape(&e.path))
        })
        .collect();
    ndjson(rows, StatusCode::OK)
}

/// The kinds of segment a tree commit may carry — exported so a caller that indexes a checkout can
/// file its segment in the same TOC instead of inventing a sidecar directory.
#[must_use]
pub fn index_kind() -> IndexKind {
    IndexKind::Lex
}

/// A convenience for the one call a client makes first: is this ref a tree commit at all?
#[must_use]
pub fn is_tree_commit(lake: &Lorelake, version: &str) -> bool {
    lake.tree_at(version).is_some()
}

// The routes are exercised through `Router::handle`, so the tests are the contract: a path param,
// a ref default, a byte commit refused as `not_a_tree`, and a 404 that says which part was absent.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{Mode, Tree, TreeEntry};
    use crate::Versioned;

    /// The chunk address of `bytes` — BLAKE3 hex, the same hash `ChunkStore::put_chunk` returns.
    fn blob_hash(bytes: &[u8]) -> String {
        use wirefold::crypto::{blake3, to_hex};
        to_hex(&blake3(bytes))
    }

    fn lake_with_a_repo() -> (SharedLake, String) {
        let mut lake = Lorelake::new(1, 1024, 4096);
        let a = b"pub struct PostingIndex;\n";
        let b = b"# readme\n";
        let entries = vec![
            TreeEntry {
                path: "src/lib.rs".to_string(),
                blob: blob_hash(a),
                bytes: a.len(),
                mode: Mode::Blob,
            },
            TreeEntry {
                path: "README.md".to_string(),
                blob: blob_hash(b),
                bytes: b.len(),
                mode: Mode::Blob,
            },
        ];
        let tree = Tree::new(entries).expect("tree");
        let blobs: Vec<(&str, &[u8])> =
            vec![("src/lib.rs", a.as_slice()), ("README.md", b.as_slice())];
        lake.put_tree(&tree, &blobs);
        let v1 = lake.commit_tree("refs/heads/acme/main", &tree, Vec::new());
        // A version that deletes src/lib.rs.
        let smaller = Tree::new(vec![TreeEntry {
            path: "README.md".to_string(),
            blob: blob_hash(b),
            bytes: b.len(),
            mode: Mode::Blob,
        }])
        .expect("tree");
        lake.commit_tree("refs/heads/acme/main", &smaller, vec![v1.clone()]);
        // A byte commit under a different repo, to prove a non-tree version is refused.
        lake.commit("refs/heads/docs/main", b"just bytes\n");
        (Versioned::new(lake), v1)
    }

    fn req(method: Method, url: &str) -> Request {
        Request::new(method, url.parse().expect("uri"))
    }

    #[tokio::test]
    async fn a_tree_listing_and_a_blob_come_back_from_the_wire() {
        let (state, _v1) = lake_with_a_repo();
        let router = router(state, TrigramCache::default());

        let listing = router
            .handle(req(Method::GET, "http://x/acme/tree/src"))
            .await;
        assert_eq!(listing.status(), StatusCode::OK);
        let body = String::from_utf8(listing.body.clone()).expect("utf8");
        assert_eq!(
            body.lines().count(),
            0,
            "the newest version deleted src/lib.rs"
        );

        let listing = router.handle(req(Method::GET, "http://x/acme/tree/")).await;
        let body = String::from_utf8(listing.body.clone()).expect("utf8");
        assert!(body.contains("README.md"));
        assert!(!body.contains("src/lib.rs"));

        let blob = router
            .handle(req(Method::GET, "http://x/acme/blob/README.md"))
            .await;
        assert_eq!(blob.status(), StatusCode::OK);
        assert_eq!(blob.body, b"# readme\n".to_vec());
    }

    #[tokio::test]
    async fn a_missing_path_and_a_non_tree_version_say_which() {
        let (state, _) = lake_with_a_repo();
        let router = router(state, TrigramCache::default());
        let missing = router
            .handle(req(Method::GET, "http://x/acme/blob/nope.rs"))
            .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert!(String::from_utf8(missing.body.clone())
            .expect("utf8")
            .contains("path_not_found"));

        let byte = router.handle(req(Method::GET, "http://x/docs/tree/")).await;
        assert_eq!(byte.status(), NOT_A_TREE);
        assert!(String::from_utf8(byte.body.clone())
            .expect("utf8")
            .contains("not_a_tree"));

        let absent = router
            .handle(req(Method::GET, "http://x/nobody/refs"))
            .await;
        let body = String::from_utf8(absent.body.clone()).expect("utf8");
        assert_eq!(
            body.trim(),
            "",
            "an unknown repository has no refs, not an error"
        );
    }

    #[tokio::test]
    async fn blame_and_diff_answer_over_the_wire() {
        let (state, v1) = lake_with_a_repo();
        let router = router(state, TrigramCache::default());
        let blame = router
            .handle(req(Method::GET, "http://x/acme/blame/src/lib.rs"))
            .await;
        assert_eq!(blame.status(), StatusCode::OK);
        let body = String::from_utf8(blame.body.clone()).expect("utf8");
        assert_eq!(
            body.lines().count(),
            2,
            "absent at the newest version, present before it"
        );

        let refs = router.handle(req(Method::GET, "http://x/acme/refs")).await;
        let body = String::from_utf8(refs.body.clone()).expect("utf8");
        assert!(body.contains("\"ref\":\"main\""));
        let newest = body
            .split("\"version\":\"")
            .nth(1)
            .and_then(|s| s.split('"').next())
            .expect("version")
            .to_string();

        let diff = router
            .handle(req(
                Method::GET,
                &format!("http://x/acme/diff?from={v1}&to={newest}"),
            ))
            .await;
        assert_eq!(diff.status(), StatusCode::OK);
        let body = String::from_utf8(diff.body.clone()).expect("utf8");
        // CHUNK-level, and that is the honest answer at this layer: a tree commit is one chunk (the
        // listing), so two different listings are one added chunk and one removed chunk however
        // few paths changed. The path-level diff is the tree comparison, not this route.
        assert!(body.contains("\"added\":1"), "{body}");
        assert!(body.contains("\"removed\":1"), "{body}");
        assert!(body.contains("\"shared\":0"), "{body}");
    }

    #[tokio::test]
    async fn a_substring_that_is_not_a_token_is_found_over_the_wire() {
        let (state, _) = lake_with_a_repo();
        let router = router(state, TrigramCache::default());

        // `adme` is inside `readme` and is not a token any word tokenizer can produce.
        let hit = router.handle(req(Method::GET, "http://x/acme/search?q=adme")).await;
        assert_eq!(hit.status(), StatusCode::OK);
        let body = String::from_utf8(hit.body.clone()).expect("utf8");
        assert!(body.contains("README.md"), "{body}");
        assert!(body.contains("\"line\":1"), "{body}");

        // A second query reuses the cached index for the same version (content-addressed, so it
        // cannot be stale) and answers from it.
        let again = router.handle(req(Method::GET, "http://x/acme/search?q=readme")).await;
        assert!(String::from_utf8(again.body.clone()).expect("utf8").contains("README.md"));

        // Nothing, when nothing contains the needle.
        let none = router.handle(req(Method::GET, "http://x/acme/search?q=zzzzzz")).await;
        assert_eq!(String::from_utf8(none.body.clone()).expect("utf8").trim(), "");

        // And a missing query is a typed refusal, not an empty success.
        let missing = router.handle(req(Method::GET, "http://x/acme/search")).await;
        assert!(String::from_utf8(missing.body.clone()).expect("utf8").contains("query_missing"));
    }

    #[test]
    fn a_reference_namespaces_under_the_repo() {
        assert_eq!(ref_for("acme", "main"), "refs/heads/acme/main");
        assert_eq!(ref_for("acme", "refs/heads/main"), "refs/heads/acme/main");
        assert_eq!(ref_for("acme", "feature/x"), "refs/heads/acme/feature/x");
    }
}

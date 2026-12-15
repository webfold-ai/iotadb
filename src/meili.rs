//! **Meilisearch-compatible search face** — the posting face wearing Meilisearch's vocabulary.
//!
//! The closure for "fulltext search engine": every endpoint an Open Mercato deployment actually
//! calls maps onto the posting face (the `LXS3` segment, BM25/membership) that `http.rs` already
//! serves at `/:table/search`. Same move `s3.rs` makes for the object store and `resp.rs` makes
//! for the row face — a foreign system's route vocabulary over a face we already have. No
//! Meilisearch binary, no Rust Meilisearch client, no reimplementation of its engine.
//!
//! **Scope is the caller, not the spec.** The `meilisearch` JS client drives this, and the Open
//! Mercato fulltext driver (`packages/search/src/fulltext/drivers/meilisearch/index.ts`) uses
//! exactly nine operations. Everything else Meilisearch offers is deliberately absent — the
//! deliverable is the drop-in, not a clone.
//!
//! Routes (nest at `/meili`, so `MEILISEARCH_HOST=http://host:8081/meili` — no new port):
//! - `GET    /meili/health`                       — `{"status":"available"}`
//! - `POST   /meili/indexes`                      — create index (`{"uid":…,"primaryKey":"_id"}`)
//! - `DELETE /meili/indexes/:uid`                 — drop index
//! - `PATCH  /meili/indexes/:uid/settings`        — record searchable attributes
//! - `POST   /meili/indexes/:uid/search`          — the posting face (`{"q":…,"limit":…}`)
//! - `POST   /meili/indexes/:uid/documents`       — upsert documents (JSON array)
//! - `POST   /meili/indexes/:uid/documents/delete` — delete by filter
//! - `DELETE /meili/indexes/:uid/documents/:id`   — delete one document
//! - `GET    /meili/indexes/:uid/stats`           — document count
//!
//! **Documents are stored verbatim.** A hit must return the caller's own document (Open Mercato
//! reads `_entityId`, presenter fields, links off it), so each document's raw JSON text is kept as
//! written and echoed back inside `hits` untouched. Only `_id` is extracted, to key the record.
//! That avoids a general JSON parser in this shim entirely: the two structural operations needed
//! are splitting a top-level array into its elements and pulling one scalar field out of an
//! object, both string-depth scans (`split_json_array`, `field_str`).
//!
//! **The index rebuilds per query**, matching the convention `http.rs`'s module doc already states
//! for the posting/vector routes: the `LXS3` builder has no incremental insert, so the corpus
//! accumulates and the index is built fresh on each search. Honest for this surface; a large
//! corpus under high query volume would want the cached-and-invalidated design `iotadb::Db`
//! already demonstrates.
//!
//! **Writes answer with a task envelope, never a task queue.** Meilisearch is async and its client
//! returns an `EnqueuedTask`; the Open Mercato driver never calls `waitForTask`, so a well-formed
//! envelope is the whole contract. Writes here are applied synchronously before the envelope is
//! returned, which is strictly stronger than what the caller expects.

use crate::http_stack::{Method, PathParams, Request, Response, Router, StatusCode};
use crate::lex_bm25::{Bm25Index, LexBm25Segment};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex;

/// One index: its documents in insertion order, and the attributes a search scans.
#[derive(Default)]
pub struct MeiliIndex {
    /// `(_id, the document's raw JSON text as the caller wrote it)`.
    docs: Vec<(String, String)>,
    /// Attributes `PATCH /settings` marked searchable. Empty ⇒ scan the whole document text.
    searchable: Vec<String>,
}

/// Every index, keyed by uid, shared across concurrent request handlers.
pub type SharedMeili = Arc<Mutex<HashMap<String, MeiliIndex>>>;

/// Monotonic task ids for the enqueued-task envelopes. Never read back — the caller only needs
/// each response to carry a distinct, increasing `taskUid`.
static TASK_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_task() -> u64 {
    TASK_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn path_param(req: &Request, name: &str) -> Option<String> {
    req.extensions()
        .get::<PathParams>()
        .and_then(|p| p.get(name).map(str::to_string))
}

fn body_text(req: &Request) -> String {
    String::from_utf8_lossy(req.body()).to_string()
}

// ── the two structural scans (no general JSON parser needed here) ───────────────────────────────

/// Split a top-level JSON array into its element texts, verbatim. Depth-counted over `{}`/`[]`
/// with string and escape awareness, so nested objects and braces inside strings are safe.
/// Anything that is not an array yields a single element (the caller sent one bare object).
fn split_json_array(s: &str) -> Vec<String> {
    let t = s.trim();
    if !t.starts_with('[') {
        return if t.is_empty() {
            Vec::new()
        } else {
            vec![t.to_string()]
        };
    }
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut in_str = false;
    let mut esc = false;
    for (i, c) in t.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        if in_str {
            match c {
                '\\' => esc = true,
                '"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '{' | '[' => {
                depth += 1;
                if depth == 2 {
                    start = i;
                }
            }
            '}' | ']' => {
                if depth == 2 {
                    out.push(t[start..=i].to_string());
                }
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    out
}

/// Pull the string value of a top-level `"key": "value"` out of a JSON object, unescaping the
/// standard short escapes. Returns `None` when the key is absent or its value is not a string.
fn field_str(obj: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let mut from = 0usize;
    while let Some(rel) = obj[from..].find(&pat) {
        let after = from + rel + pat.len();
        let rest = obj[after..].trim_start();
        if let Some(rest) = rest.strip_prefix(':') {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('"') {
                let mut val = String::new();
                let mut esc = false;
                for c in rest.chars() {
                    if esc {
                        val.push(match c {
                            'n' => '\n',
                            'r' => '\r',
                            't' => '\t',
                            other => other,
                        });
                        esc = false;
                    } else if c == '\\' {
                        esc = true;
                    } else if c == '"' {
                        return Some(val);
                    } else {
                        val.push(c);
                    }
                }
                return Some(val);
            }
        }
        from = after;
    }
    None
}

/// Pull the numeric value of a top-level `"key": 123` out of a JSON object.
fn field_num(obj: &str, key: &str) -> Option<usize> {
    let pat = format!("\"{key}\"");
    let rel = obj.find(&pat)?;
    let rest = obj[rel + pat.len()..]
        .trim_start()
        .strip_prefix(':')?
        .trim_start();
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The text a search scans for one document: the configured searchable attributes' values joined,
/// or the whole document text when no attributes were configured.
fn doc_text(doc: &str, searchable: &[String]) -> String {
    if searchable.is_empty() {
        return doc.to_string();
    }
    let mut parts: Vec<String> = Vec::new();
    for attr in searchable {
        if let Some(v) = field_str(doc, attr) {
            parts.push(v);
        }
    }
    if parts.is_empty() {
        doc.to_string()
    } else {
        parts.join(" ")
    }
}

// ── handlers ────────────────────────────────────────────────────────────────────────────────────

/// `GET /health` — the driver's connectivity probe (`meiliClient.health()`).
async fn health(_state: SharedMeili, _req: Request) -> Response {
    json(StatusCode::OK, "{\"status\":\"available\"}".to_string())
}

/// The `{"uid":…,"primaryKey":"_id",…}` object Meilisearch returns to describe one index.
fn index_descriptor(uid: &str) -> String {
    format!(
        "{{\"uid\":{},\"primaryKey\":\"_id\",\"createdAt\":\"1970-01-01T00:00:00.000Z\",\"updatedAt\":\"1970-01-01T00:00:00.000Z\"}}",
        crate::http::json_escape(uid)
    )
}

/// `GET /indexes` — list indexes, paginated envelope. The Open Mercato driver never calls this,
/// but `mercato search test-meilisearch` does as its connectivity check, and clients probe it.
async fn list_indexes(state: SharedMeili, _req: Request) -> Response {
    let guard = state.lock().await;
    let mut uids: Vec<&String> = guard.keys().collect();
    uids.sort();
    let results: Vec<String> = uids.iter().map(|u| index_descriptor(u)).collect();
    json(
        StatusCode::OK,
        format!(
            "{{\"results\":[{}],\"offset\":0,\"limit\":{},\"total\":{}}}",
            results.join(","),
            results.len().max(20),
            results.len()
        ),
    )
}

/// `GET /indexes/:uid` — describe one index, or 404 when it does not exist.
async fn get_index(state: SharedMeili, req: Request) -> Response {
    let Some(uid) = path_param(&req, "uid") else {
        return json(StatusCode::BAD_REQUEST, err("missing index uid"));
    };
    if state.lock().await.contains_key(&uid) {
        json(StatusCode::OK, index_descriptor(&uid))
    } else {
        json(
            StatusCode::NOT_FOUND,
            err(&format!("index {uid} not found")),
        )
    }
}

/// `POST /indexes` — create an index. Idempotent: an existing uid is left as it is.
async fn create_index(state: SharedMeili, req: Request) -> Response {
    let body = body_text(&req);
    let Some(uid) = field_str(&body, "uid") else {
        return json(StatusCode::BAD_REQUEST, err("missing uid"));
    };
    state.lock().await.entry(uid.clone()).or_default();
    json(StatusCode::ACCEPTED, task(&uid, "indexCreation"))
}

/// `DELETE /indexes/:uid` — drop an index and everything in it.
async fn delete_index(state: SharedMeili, req: Request) -> Response {
    let Some(uid) = path_param(&req, "uid") else {
        return json(StatusCode::BAD_REQUEST, err("missing index uid"));
    };
    state.lock().await.remove(&uid);
    json(StatusCode::ACCEPTED, task(&uid, "indexDeletion"))
}

/// `PATCH /indexes/:uid/settings` — record `searchableAttributes`. Other Meilisearch settings are
/// accepted and ignored: the posting face has no ranking rules or typo tolerance to configure.
async fn update_settings(state: SharedMeili, req: Request) -> Response {
    let Some(uid) = path_param(&req, "uid") else {
        return json(StatusCode::BAD_REQUEST, err("missing index uid"));
    };
    let body = body_text(&req);
    let attrs: Vec<String> = match body.find("\"searchableAttributes\"") {
        Some(at) => {
            let tail = &body[at..];
            match (tail.find('['), tail.find(']')) {
                (Some(a), Some(b)) if b > a => tail[a + 1..b]
                    .split(',')
                    .filter_map(|p| {
                        let p = p.trim().trim_matches('"').trim();
                        (!p.is_empty()).then(|| p.to_string())
                    })
                    .collect(),
                _ => Vec::new(),
            }
        }
        None => Vec::new(),
    };
    state
        .lock()
        .await
        .entry(uid.clone())
        .or_default()
        .searchable = attrs;
    json(StatusCode::ACCEPTED, task(&uid, "settingsUpdate"))
}

/// `POST /indexes/:uid/documents` — upsert. Documents keyed by `_id`; an existing `_id` is
/// replaced in place so re-indexing a record does not duplicate it.
async fn add_documents(state: SharedMeili, req: Request) -> Response {
    let Some(uid) = path_param(&req, "uid") else {
        return json(StatusCode::BAD_REQUEST, err("missing index uid"));
    };
    let body = body_text(&req);
    let mut guard = state.lock().await;
    let index = guard.entry(uid.clone()).or_default();
    for doc in split_json_array(&body) {
        let Some(id) = field_str(&doc, "_id") else {
            continue;
        };
        match index.docs.iter_mut().find(|(existing, _)| *existing == id) {
            Some(slot) => slot.1 = doc,
            None => index.docs.push((id, doc)),
        }
    }
    json(StatusCode::ACCEPTED, task(&uid, "documentAdditionOrUpdate"))
}

/// `DELETE /indexes/:uid/documents/:id` — drop one document.
async fn delete_document(state: SharedMeili, req: Request) -> Response {
    let (Some(uid), Some(id)) = (path_param(&req, "uid"), path_param(&req, "id")) else {
        return json(
            StatusCode::BAD_REQUEST,
            err("missing index uid or document id"),
        );
    };
    if let Some(index) = state.lock().await.get_mut(&uid) {
        index.docs.retain(|(existing, _)| *existing != id);
    }
    json(StatusCode::ACCEPTED, task(&uid, "documentDeletion"))
}

/// `POST /indexes/:uid/documents/delete` — delete by filter. The driver's filters are equality on
/// one attribute (`_entityId = "x"`), so a document is dropped when it carries every
/// `"attr":"value"` pair the filter names; a filter naming nothing drops nothing.
async fn delete_documents(state: SharedMeili, req: Request) -> Response {
    let Some(uid) = path_param(&req, "uid") else {
        return json(StatusCode::BAD_REQUEST, err("missing index uid"));
    };
    let body = body_text(&req);
    let filter = field_str(&body, "filter").unwrap_or_else(|| body.clone());
    let pairs: Vec<(String, String)> = filter
        .split(" AND ")
        .filter_map(|clause| {
            let (k, v) = clause.split_once('=')?;
            let k = k.trim().trim_matches(['"', '\'']).trim().to_string();
            let v = v.trim().trim_matches(['"', '\'']).trim().to_string();
            (!k.is_empty() && !v.is_empty()).then_some((k, v))
        })
        .collect();
    if pairs.is_empty() {
        return json(StatusCode::ACCEPTED, task(&uid, "documentDeletion"));
    }
    if let Some(index) = state.lock().await.get_mut(&uid) {
        index.docs.retain(|(_, doc)| {
            !pairs
                .iter()
                .all(|(k, v)| field_str(doc, k).as_deref() == Some(v.as_str()))
        });
    }
    json(StatusCode::ACCEPTED, task(&uid, "documentDeletion"))
}

/// `POST /indexes/:uid/search` — the posting face under Meilisearch's response shape. An empty
/// query returns the corpus head, which is how the driver enumerates an index.
async fn search(state: SharedMeili, req: Request) -> Response {
    let Some(uid) = path_param(&req, "uid") else {
        return json(StatusCode::BAD_REQUEST, err("missing index uid"));
    };
    let body = body_text(&req);
    let q = field_str(&body, "q").unwrap_or_default();
    let limit = field_num(&body, "limit").unwrap_or(20);
    let offset = field_num(&body, "offset").unwrap_or(0);

    let guard = state.lock().await;
    let Some(index) = guard.get(&uid) else {
        return json(
            StatusCode::NOT_FOUND,
            err(&format!("index {uid} not found")),
        );
    };

    // Empty query => the corpus itself, in order. Otherwise the posting face decides membership,
    // built fresh over this index's searchable text (the per-query rebuild `http.rs` documents).
    let terms: Vec<&str> = q.split_whitespace().collect();
    let matched: Vec<usize> = if terms.is_empty() {
        (0..index.docs.len()).collect()
    } else {
        let texts: Vec<String> = index
            .docs
            .iter()
            .map(|(_, d)| doc_text(d, &index.searchable))
            .collect();
        let bytes = Bm25Index::build(
            texts
                .iter()
                .enumerate()
                .map(|(i, t)| (i as u64, t.as_str())),
        )
        .segment_bytes();
        let Some(posting) = LexBm25Segment::open(&bytes) else {
            return json(
                StatusCode::INTERNAL_SERVER_ERROR,
                err("the index segment did not open"),
            );
        };
        // Meilisearch ANDs a multi-word query: a document must carry every term. Searching the
        // raw query string instead would look for "portal admin" as one token and match nothing.
        // Intersect per-term hit sets, then emit in corpus order so paging is stable.
        let mut keep: Option<std::collections::HashSet<usize>> = None;
        for term in &terms {
            let hits: std::collections::HashSet<usize> = posting
                .member_ids(term)
                .into_iter()
                .map(|id| id as usize)
                .collect();
            keep = Some(match keep {
                None => hits,
                Some(prev) => prev.intersection(&hits).copied().collect(),
            });
            if keep.as_ref().is_some_and(|k| k.is_empty()) {
                break;
            }
        }
        let keep = keep.unwrap_or_default();
        (0..index.docs.len()).filter(|i| keep.contains(i)).collect()
    };

    let total = matched.len();
    let page: Vec<&str> = matched
        .into_iter()
        .skip(offset)
        .take(limit)
        .filter_map(|i| index.docs.get(i).map(|(_, d)| d.as_str()))
        .collect();

    json(
        StatusCode::OK,
        format!(
            "{{\"hits\":[{}],\"query\":{},\"processingTimeMs\":0,\"limit\":{},\"offset\":{},\"estimatedTotalHits\":{}}}",
            page.join(","),
            crate::http::json_escape(&q),
            limit,
            offset,
            total
        ),
    )
}

/// `GET /indexes/:uid/stats` — the driver reads `numberOfDocuments` off this.
async fn stats(state: SharedMeili, req: Request) -> Response {
    let Some(uid) = path_param(&req, "uid") else {
        return json(StatusCode::BAD_REQUEST, err("missing index uid"));
    };
    let n = state
        .lock()
        .await
        .get(&uid)
        .map(|i| i.docs.len())
        .unwrap_or(0);
    json(
        StatusCode::OK,
        format!("{{\"numberOfDocuments\":{n},\"isIndexing\":false,\"fieldDistribution\":{{}}}}"),
    )
}

/// Build the Meilisearch-vocabulary router over `state`, to be nested under `/meili`.
pub fn router(state: SharedMeili) -> Router {
    macro_rules! bind {
        ($handler:expr) => {{
            let state = state.clone();
            move |req: Request| {
                let state = state.clone();
                async move { $handler(state, req).await }
            }
        }};
    }
    Router::new()
        .route(Method::GET, "/health", bind!(health))
        .route(Method::GET, "/indexes", bind!(list_indexes))
        .route(Method::POST, "/indexes", bind!(create_index))
        .route(Method::GET, "/indexes/:uid", bind!(get_index))
        .route(Method::DELETE, "/indexes/:uid", bind!(delete_index))
        .route(
            Method::PATCH,
            "/indexes/:uid/settings",
            bind!(update_settings),
        )
        .route(Method::POST, "/indexes/:uid/search", bind!(search))
        .route(
            Method::POST,
            "/indexes/:uid/documents",
            bind!(add_documents),
        )
        .route(
            Method::POST,
            "/indexes/:uid/documents/delete",
            bind!(delete_documents),
        )
        .route(
            Method::DELETE,
            "/indexes/:uid/documents/:id",
            bind!(delete_document),
        )
        .route(Method::GET, "/indexes/:uid/stats", bind!(stats))
}

// ── helpers (inlined to keep meili.rs self-contained, as s3.rs is) ──────────────────────────────

/// The enqueued-task envelope every write answers with. The write already happened; this is the
/// shape the client's `EnqueuedTask` expects, nothing more.
fn task(uid: &str, kind: &str) -> String {
    format!(
        "{{\"taskUid\":{},\"indexUid\":{},\"status\":\"enqueued\",\"type\":\"{}\",\"enqueuedAt\":\"1970-01-01T00:00:00.000Z\"}}",
        next_task(),
        crate::http::json_escape(uid),
        kind
    )
}

fn err(message: &str) -> String {
    format!(
        "{{\"message\":{},\"code\":\"bad_request\",\"type\":\"invalid_request\"}}",
        crate::http::json_escape(message)
    )
}

/// Meilisearch answers `application/json`, not the NDJSON the native iotadb routes use — the JS
/// client parses the body as one JSON value.
fn json(status: StatusCode, body: String) -> Response {
    Response::new(status, body).with_header(
        "content-type",
        crate::http_stack::header_value("application/json"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_a_document_array_with_nested_objects() {
        let a = split_json_array(r#"[{"_id":"1","p":{"t":"x"}},{"_id":"2","p":{"t":"y"}}]"#);
        assert_eq!(a.len(), 2);
        assert_eq!(field_str(&a[0], "_id").as_deref(), Some("1"));
        assert_eq!(field_str(&a[1], "_id").as_deref(), Some("2"));
    }

    #[test]
    fn braces_inside_strings_do_not_split() {
        let a = split_json_array(r#"[{"_id":"1","name":"a}{b"},{"_id":"2","name":"c"}]"#);
        assert_eq!(a.len(), 2);
        assert_eq!(field_str(&a[1], "_id").as_deref(), Some("2"));
    }

    #[test]
    fn field_str_skips_a_key_appearing_as_a_value() {
        // "_id" occurring as someone else's value must not be mistaken for the key.
        let doc = r#"{"note":"_id","_id":"real"}"#;
        assert_eq!(field_str(doc, "_id").as_deref(), Some("real"));
    }

    #[test]
    fn doc_text_prefers_configured_searchable_attributes() {
        let doc = r#"{"_id":"1","title":"hello","secret":"nope"}"#;
        let only_title = doc_text(doc, &["title".to_string()]);
        assert_eq!(only_title, "hello");
        assert!(!only_title.contains("nope"));
    }

    #[test]
    fn doc_text_falls_back_to_the_whole_document() {
        let doc = r#"{"_id":"1","title":"hello"}"#;
        assert_eq!(doc_text(doc, &[]), doc);
    }

    #[test]
    fn task_uids_increase() {
        let a = task("i", "documentAdditionOrUpdate");
        let b = task("i", "documentAdditionOrUpdate");
        assert_ne!(a, b);
    }

    /// The whole contract, over the real server, in the order the `meilisearch` JS client drives
    /// it from Open Mercato's fulltext driver: health, createIndex, updateSettings, addDocuments,
    /// search, getStats, deleteDocument, deleteIndex.
    #[tokio::test]
    async fn open_mercato_round_trip_over_real_http() {
        use crate::http::{test_server, AppState};
        use crate::http_stack::Client;
        use std::collections::HashMap as Map;

        let state = AppState {
            fold: crate::Versioned::new(Map::new()),
            posting: Arc::new(std::sync::Mutex::new(
                crate::posting_durable::PostingStore::ephemeral(),
            )),
            events: Arc::new(std::sync::Mutex::new(
                crate::event_log::EventStore::unavailable(),
            )),
            vector: crate::Versioned::new(Map::new()),
            stream: Arc::new(Mutex::new(Map::new())),
            stream_groups: Arc::new(Mutex::new(Map::new())),
            lake: crate::Versioned::new(crate::Lorelake::new(64, 256, 4096)),
            s3_dir: None,
            meili: Arc::new(Mutex::new(Map::new())),
        };
        let (addr, _server) = test_server(state).await;

        let base = format!("http://{addr}/meili");
        let client = Client::new();

        let health = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(health.status(), StatusCode::OK);
        assert!(health.text().await.unwrap().contains("available"));

        // `mercato search test-meilisearch` lists indexes right after health.
        let empty = client.get(format!("{base}/indexes")).send().await.unwrap();
        assert_eq!(empty.status(), StatusCode::OK);
        assert!(empty.text().await.unwrap().contains("\"total\":0"));

        client
            .post(format!("{base}/indexes"))
            .body(r#"{"uid":"om_tenant1","primaryKey":"_id"}"#.to_string())
            .send()
            .await
            .unwrap();

        client
            .request(Method::PATCH, format!("{base}/indexes/om_tenant1/settings"))
            .body(r#"{"searchableAttributes":["title","body"]}"#.to_string())
            .send()
            .await
            .unwrap();

        // Two documents, the shape Open Mercato indexes: _id, _entityId, presenter fields.
        let docs = r#"[
          {"_id":"a1","_entityId":"msp:service","title":"managed firewall","body":"perimeter security"},
          {"_id":"b2","_entityId":"msp:service","title":"backup vault","body":"offsite retention"}
        ]"#;
        let added = client
            .post(format!("{base}/indexes/om_tenant1/documents"))
            .body(docs.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(added.status(), StatusCode::ACCEPTED);
        assert!(added
            .text()
            .await
            .unwrap()
            .contains("\"status\":\"enqueued\""));

        let stats = client
            .get(format!("{base}/indexes/om_tenant1/stats"))
            .send()
            .await
            .unwrap();
        assert!(stats
            .text()
            .await
            .unwrap()
            .contains("\"numberOfDocuments\":2"));

        let listed = client.get(format!("{base}/indexes")).send().await.unwrap();
        let listed_body = listed.text().await.unwrap();
        assert!(
            listed_body.contains("\"uid\":\"om_tenant1\""),
            "index must be listed: {listed_body}"
        );
        assert!(listed_body.contains("\"total\":1"));
        let described = client
            .get(format!("{base}/indexes/om_tenant1"))
            .send()
            .await
            .unwrap();
        assert_eq!(described.status(), StatusCode::OK);
        let absent = client
            .get(format!("{base}/indexes/nope"))
            .send()
            .await
            .unwrap();
        assert_eq!(absent.status(), StatusCode::NOT_FOUND);

        // The posting face decides the hit; the caller's own document comes back untouched.
        let found = client
            .post(format!("{base}/indexes/om_tenant1/search"))
            .body(r#"{"q":"firewall","limit":20}"#.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(found.status(), StatusCode::OK);
        let body = found.text().await.unwrap();
        assert!(
            body.contains("\"estimatedTotalHits\":1"),
            "expected exactly one hit: {body}"
        );
        assert!(
            body.contains("\"_id\":\"a1\""),
            "hit must carry the document: {body}"
        );
        assert!(body.contains("\"_entityId\":\"msp:service\""));
        assert!(
            !body.contains("\"_id\":\"b2\""),
            "non-matching doc must not appear: {body}"
        );

        // A multi-word query ANDs its terms — the regression that made `mercato search query
        // --query "Portal Admin"` return nothing while the single word "firewall" worked.
        let multi = client
            .post(format!("{base}/indexes/om_tenant1/search"))
            .body(r#"{"q":"managed firewall","limit":20}"#.to_string())
            .send()
            .await
            .unwrap();
        let multi_body = multi.text().await.unwrap();
        assert!(
            multi_body.contains("\"estimatedTotalHits\":1"),
            "multi-word AND must match: {multi_body}"
        );
        assert!(multi_body.contains("\"_id\":\"a1\""));

        // Terms spread across different documents must AND to nothing, not OR to both.
        let disjoint = client
            .post(format!("{base}/indexes/om_tenant1/search"))
            .body(r#"{"q":"firewall vault","limit":20}"#.to_string())
            .send()
            .await
            .unwrap();
        assert!(disjoint
            .text()
            .await
            .unwrap()
            .contains("\"estimatedTotalHits\":0"));

        // A term only present in an attribute that is NOT searchable must not match.
        let scoped = client
            .post(format!("{base}/indexes/om_tenant1/search"))
            .body(r#"{"q":"tenant1","limit":20}"#.to_string())
            .send()
            .await
            .unwrap();
        assert!(scoped
            .text()
            .await
            .unwrap()
            .contains("\"estimatedTotalHits\":0"));

        // Upsert on an existing _id replaces rather than duplicating.
        client
            .post(format!("{base}/indexes/om_tenant1/documents"))
            .body(r#"[{"_id":"a1","_entityId":"msp:service","title":"managed firewall v2","body":"x"}]"#.to_string())
            .send()
            .await
            .unwrap();
        let after = client
            .get(format!("{base}/indexes/om_tenant1/stats"))
            .send()
            .await
            .unwrap();
        assert!(after
            .text()
            .await
            .unwrap()
            .contains("\"numberOfDocuments\":2"));

        client
            .request(
                Method::DELETE,
                format!("{base}/indexes/om_tenant1/documents/a1"),
            )
            .send()
            .await
            .unwrap();
        let one_left = client
            .get(format!("{base}/indexes/om_tenant1/stats"))
            .send()
            .await
            .unwrap();
        assert!(one_left
            .text()
            .await
            .unwrap()
            .contains("\"numberOfDocuments\":1"));

        client
            .request(Method::DELETE, format!("{base}/indexes/om_tenant1"))
            .send()
            .await
            .unwrap();
        let gone = client
            .post(format!("{base}/indexes/om_tenant1/search"))
            .body(r#"{"q":"backup"}"#.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    }
}

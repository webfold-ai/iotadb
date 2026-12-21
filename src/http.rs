//! The HTTP face — `monolith::Router` over four of five faces now: column/fold (`Table<String,
//! i64>`, the original, still the most complete), posting (face 2), vector (face 3), and the
//! stream face (`Log`/`ConsumerGroup` — job-queue/Kafka-Iggy-shaped push/poll, proven in
//! `proof/StreamGroups.lean`: `group_isolated` + `poison_is_friction`, no broker). Row has its own   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
//! wire (`crate::resp`, a real RESP2 TCP server — raw sockets, not HTTP). Edge stays in-process
//! only (no wire route yet — a real follow-on, not silently dropped).
//!
//! **The convention** (matches agentvfs's `LakehouseResource`, `crates/agentvfs/src/resources.rs`   CITATION-EXEMPT: `agentvfs`, a tree outside `fold`
//! — the same simple, `curl`-able tree shape, no SQL): `GET /` lists table names + row counts;
//! `GET /<table>` streams that table's rows as NDJSON (one JSON object per line,
//! `application/x-ndjson`); `POST /<table>/ingest` folds more rows in, proving the fold surface is
//! a live fold, not a static snapshot — a late shard merges via the same order-free, incremental
//! `fold_group` `lib.rs` already proves (`streaming_law`), just reached over the wire now.
//!
//! **Posting is a durable document store** (`posting_durable.rs`: upsert/delete/drop by id, journaled when the server has a
//! data directory, BM25 at `/<table>/bm25`); the `search`/`search_prefix` membership routes read the same cached `LXS3`
//! segment (`PostingStore::member`, `member_prefix`).
//!
//! **Vector: ingest appends, the index is cached per table.** `POST /<table>/vector/ingest` appends to that table's `(id, vector)`
//! corpus; the first `nearest`/`k_nearest` after a write builds one `LshIndex` over it (`VectorTable::index`) and every later
//! query reuses it until the next write to that table (an untouched table keeps its index across other tables' writes).
//! A write costs O(corpus) to rebuild on the next query. **`nearest` is approximate above 256 points**: `LshIndex` scans exactly
//! below that and is probabilistic above it (the previous k-d tree was exact at any size; recall is pinned by
//! `lsh_recall_above_the_brute_force_threshold_is_pinned`).
//!
//! **Fold/posting/vector are snapshot-isolated reads, not `Mutex`-blocked ones.** `SharedFold`/
//! `SharedPosting`/`SharedVector` used to be `Arc<Mutex<HashMap<...>>>` — every read handler held
//! the lock for the whole request, so a single slow ingest blocked every concurrent list/search/
//! nearest call across every table, not just the one being written. They are now
//! [`crate::Versioned`] (the same pointer-swap-as-transaction primitive `s3.rs` uses over
//! `Lorelake`, generalized to a plain `HashMap`): a read handler calls [`Versioned::pin`] once — an
//! `Arc` clone, O(1) — and reads through that snapshot afterward with no lock held; a write handler
//! calls [`Versioned::write`], which mutates a private clone and publishes it, so an in-flight
//! reader's pinned view of a table can never change under it. The stream/consumer-group face
//! (`SharedStream`/`SharedGroups`) deliberately stays `Mutex`-guarded — `ConsumerGroup::poll` is a
//! linearizable read-**and**-advance-offset operation; reading a stale pinned snapshot for `poll`
//! would let two overlapping "unread" views hand the same record to a consumer group twice, which
//! is a correctness regression a job queue cannot accept, not an isolation improvement.
//!
//! **Stream: `POST /<topic>/push`, `POST /<topic>/poll?group=<name>`.** A job-queue replacement
//! (BullMQ, Kafka, Iggy) doesn't need those systems' own wire choreography (BullMQ's Lua-scripted
//! Redis list dance) — it needs the SEMANTIC: a durable ordered log, independent per-consumer
//! offsets, poison records isolated rather than silently dropped. That's exactly `Log<String>` +
//! `ConsumerGroup::poll` + `Law<String>`, already proven and already implemented; this is just
//! reaching it over the wire, the same move RESP made for the row face. The poison rule for this
//! generic wire surface: a record is valid iff it parses as JSON (any well-formed payload a real
//! caller would enqueue) — malformed JSON is friction, returned separately, never silently dropped.

use super::{
    fold_group, group_sum, lsh::LshIndex, meili, s3, ConsumerGroup, Law, Log, Polled, Versioned,
};
use crate::posting_durable::{PostingDoc, PostingStore, MAX_DOCS_PER_WRITE, MAX_FIELD_BYTES};
#[path = "events_http.rs"]
mod events_http;
pub use events_http::SharedEvents;
// The code face's routes (codeface_http.rs): code.storage's vocabulary over the same `lake`.
// Mounted below at `/code`, so a repo is a ref namespace and not a second store.
#[path = "codeface_http.rs"]
pub mod codeface_http;
use crate::event_log::EventStore;
use crate::http_stack::{Method, PathParams, Request, Response, Router, StatusCode};
use crate::Lorelake;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use wirefold::Table;

/// The column/fold face's tables, keyed by name, shared across concurrent request handlers.
/// `Versioned`, not a bare `Mutex` — see the module doc's snapshot-isolation section.
pub type SharedFold = Versioned<HashMap<String, Table<String, i64>>>;
/// The posting face: its tables of `(id, text, payload)` documents, durable when the store was opened over a data
/// directory (`PostingStore::open`; see `posting_durable.rs`). A `std` mutex held only for the O(document) apply
/// plus its journal append, or for one search; never across an `.await`.
pub type SharedPosting = Arc<std::sync::Mutex<PostingStore>>;
/// The vector face's raw corpora, keyed by table name: each table is the accumulated
/// `(id, embedding)` pairs `POST /<table>/vector/ingest` has appended.
pub type SharedVector = Versioned<HashMap<String, VectorTable>>;

/// One vector table: its accumulated `(id, embedding)` points and the `LshIndex` built over them, built by the first
/// nearest query after a write and reused until the next write to THIS table. A snapshot is immutable and a write
/// publishes a new one, so the cache cannot go stale: [`append`](Self::append) is the only mutation and it drops the index.
#[derive(Default)]
pub struct VectorTable {
    points: Vec<(u64, Vec<f32>)>,
    index: std::sync::OnceLock<Arc<LshIndex<u64>>>,
}

impl Clone for VectorTable {
    // `Versioned::write` clones every table; an untouched table keeps its built index (an `Arc` clone).
    fn clone(&self) -> Self {
        let index = std::sync::OnceLock::new();
        if let Some(built) = self.index.get() {
            let _ = index.set(built.clone());
        }
        VectorTable {
            points: self.points.clone(),
            index,
        }
    }
}

impl VectorTable {
    /// A table holding `points`, with no index built yet.
    #[must_use]
    pub fn new(points: Vec<(u64, Vec<f32>)>) -> Self {
        VectorTable {
            points,
            index: std::sync::OnceLock::new(),
        }
    }

    /// Append points and invalidate the index. Returns the table size.
    pub fn append(&mut self, rows: Vec<(u64, Vec<f32>)>) -> usize {
        self.points.extend(rows);
        self.index = std::sync::OnceLock::new();
        self.points.len()
    }

    /// The index over the current points, built on first use (`LshIndex::build` over all points) and then shared.
    #[must_use]
    pub fn index(&self) -> Arc<LshIndex<u64>> {
        self.index
            .get_or_init(|| {
                Arc::new(LshIndex::build(
                    self.points.iter().map(|(id, v)| (v.clone(), *id)).collect(),
                ))
            })
            .clone()
    }
}
/// The stream face's logs, one per topic — each `push` appends, each `poll` reads a named
/// consumer group's unread records forward.
pub type SharedStream = Arc<Mutex<HashMap<String, Log<String>>>>;
/// A consumer group's offset, keyed by `(topic, group)` — persists across polls so a group only
/// ever sees records it hasn't already consumed (`ConsumerGroup`'s own isolation guarantee, now
/// addressable by name over the wire instead of held in a caller's local variable).
pub type SharedGroups = Arc<Mutex<HashMap<(String, String), ConsumerGroup>>>;

/// The JSON-well-formedness poison rule this wire surface uses (see the module doc) — a `Law<String>`
/// closure, the same shape `StreamGroups.lean`'s `UniversalThreat.Law` names.   CITATION-EXEMPT: sanguine's unmerged branch `origin/sang-data`
fn json_law() -> impl Law<String> {
    |record: &String| looks_like_json(record)
}

/// A permissive "is this at least JSON-shaped" check — balanced braces/brackets or a bare
/// string/number, not a full parser (this crate deliberately has none — see `parse_ingest_line`'s
/// own hand-rolled style). Real enough to catch the poison case this exists for: a caller enqueueing
/// raw garbage (unterminated, non-JSON text) rather than a well-formed job payload.
fn looks_like_json(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() {
        return false;
    }
    let opens = s.chars().filter(|c| *c == '{' || *c == '[').count();
    let closes = s.chars().filter(|c| *c == '}' || *c == ']').count();
    (s.starts_with('{') && s.ends_with('}') && opens == closes)
        || (s.starts_with('[') && s.ends_with(']') && opens == closes)
        || s.starts_with('"')
        || s.parse::<f64>().is_ok()
        || s == "true"
        || s == "false"
        || s == "null"
}

/// All four wire-served faces' shared state, bundled so `router`/`serve` take one value instead
/// of separate ones. Cloning is cheap (five `Arc` clones, matching how each face's own map was
/// already shared).
#[derive(Clone)]
pub struct AppState {
    pub fold: SharedFold,
    pub posting: SharedPosting,
    /// The event log face (`event_log.rs`, `events_http.rs`): an append-only, gap-free, idempotent log with a global rev,
    /// durable when the server has a data directory, unavailable (503) when it does not.
    pub events: SharedEvents,
    pub vector: SharedVector,
    pub stream: SharedStream,
    pub stream_groups: SharedGroups,
    pub lake: s3::SharedLake,
    /// Where `/s3` seals every write before acknowledging it (`IOTADB_LAKE_DIR`). `None` is the RAM-only form: `/s3` is lost on exit.
    pub s3_dir: Option<std::path::PathBuf>,
    /// The posting face under Meilisearch's vocabulary — see `meili.rs`.
    pub meili: meili::SharedMeili,
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Pull `"key":"..."` and `"value":N` out of one NDJSON ingest line — the same hand-rolled,
/// no-serde style `opsfold/src/http.rs` uses (a couple of scalar fields don't earn a JSON crate).
fn parse_ingest_line(line: &str) -> Option<(String, i64)> {
    let key = parse_str_field(line, "\"key\":\"")?;
    let value = parse_u64_field(line, "\"value\":")
        .map(|v| v as i64)
        .or_else(|| parse_neg_i64_field(line, "\"value\":"))?;
    Some((key, value))
}

/// Pull a `"pat"..."` quoted string field out of a JSON-object-per-line, unescaping `\"`/`\\` —
/// shared by every text-carrying ingest line (`key`, `text`) in this module.
fn parse_str_field(line: &str, pat: &str) -> Option<String> {
    let start = line.find(pat)? + pat.len();
    let mut out = String::new();
    let mut chars = line[start..].chars();
    loop {
        match chars.next()? {
            '\\' => out.extend(chars.next()),
            '"' => break,
            c => out.push(c),
        }
    }
    Some(out)
}

/// Pull an unsigned integer field (`"pat"N`) out of a line — shared by every `id`/non-negative
/// `value` field.
fn parse_u64_field(line: &str, pat: &str) -> Option<u64> {
    let start = line.find(pat)? + pat.len();
    let rest = line[start..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// [`parse_u64_field`]'s signed twin, for the fold face's `value` (which the original ingest
/// route allowed negative, e.g. a delta) — kept as a fallback so `parse_ingest_line`'s behavior is
/// unchanged from before this module grew the posting/vector routes.
fn parse_neg_i64_field(line: &str, pat: &str) -> Option<i64> {
    let start = line.find(pat)? + pat.len();
    let rest = line[start..].trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '-'))
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

/// Pull a `"pat"[1.0,2.0,...]` bare-numeric-array field out of a line — no nested arrays/objects
/// expected (an embedding is always a flat array), so "find the matching `]`" is exact here.
fn parse_f32_array_field(line: &str, pat: &str) -> Option<Vec<f32>> {
    let start = line.find(pat)? + pat.len();
    let end = start + line[start..].find(']')?;
    parse_f32_array(&line[start..end])
}

/// Parse a bare comma-separated float list (already stripped of its `[`/`]`) — what
/// [`parse_f32_array_field`] delegates to once it's found the brackets, and what
/// [`parse_query_vector`] delegates to for a request body.
fn parse_f32_array(inner: &str) -> Option<Vec<f32>> {
    if inner.trim().is_empty() {
        return Some(Vec::new());
    }
    inner
        .split(',')
        .map(|s| s.trim().parse::<f32>().ok())
        .collect()
}

/// Parse a `nearest`/`k_nearest` request body — a bare JSON array, e.g. `[0.1,0.2]`. Unlike
/// [`parse_f32_array_field`] (which locates `[...]` inside a larger ingest line), this requires
/// the WHOLE trimmed body to be bracketed — a body with no brackets at all (not just an empty
/// one) is a malformed request, not an empty query vector.
fn parse_query_vector(body: &str) -> Option<Vec<f32>> {
    let inner = body.trim().strip_prefix('[')?.strip_suffix(']')?;
    parse_f32_array(inner)
}

fn ndjson(status: StatusCode, body: String) -> Response {
    Response::new(status, body).with_header(
        "content-type",
        crate::http_stack::header_value("application/x-ndjson"),
    )
}

fn table_param(req: &Request) -> Option<String> {
    req.extensions()
        .get::<PathParams>()
        .and_then(|p| p.get("table").map(str::to_string))
}

fn missing_table_name() -> Response {
    ndjson(
        StatusCode::BAD_REQUEST,
        "{\"error\":\"missing table name\"}\n".to_string(),
    )
}

fn no_such_table(name: &str) -> Response {
    ndjson(
        StatusCode::NOT_FOUND,
        format!(
            "{{\"error\":{}}}\n",
            json_escape(&format!("no such table: {name}"))
        ),
    )
}

/// Pull one `name=value` pair out of the request URI's query string (`?a=1&b=2`), percent/`+`
/// decoding the value — no `url`/`serde_urlencoded` crate for a couple of scalar query params,
/// matching this module's existing hand-rolled-NDJSON style.
fn query_param(req: &Request, name: &str) -> Option<String> {
    let query = req.uri().path_and_query().split_once('?').map(|(_, q)| q)?;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if k == name {
            return Some(url_decode(v));
        }
    }
    None
}

/// `%XX`/`+` decoding — ASCII-only (fine for the token/prefix/`k` query params this module reads;
/// a non-ASCII `%XX` byte is dropped rather than mis-decoded, which never happens for real
/// alphanumeric search tokens).
fn url_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '+' => out.push(' '),
            '%' => {
                if let (Some(h), Some(l)) = (chars.next(), chars.next()) {
                    if let Ok(byte) = u8::from_str_radix(&format!("{h}{l}"), 16) {
                        if byte.is_ascii() {
                            out.push(byte as char);
                        }
                    }
                }
            }
            c => out.push(c),
        }
    }
    out
}

// ── column/fold face — GET /, GET /<table>, POST /<table>/ingest ──────────────────────────────

/// `GET /` — list every fold-face table name + its live row count, one JSON object per line.
///
/// Pins one snapshot of the whole table map and reads it lock-free — a concurrent ingest into any
/// table (even one this listing includes) cannot block or partially-update this response.
async fn list_tables(state: SharedFold, _req: Request) -> Response {
    let tables = state.pin().await;
    let mut body = String::new();
    for (name, table) in tables.iter() {
        body.push_str(&format!(
            "{{\"table\":{},\"rows\":{}}}\n",
            json_escape(name),
            table.len()
        ));
    }
    ndjson(StatusCode::OK, body)
}

/// `GET /<table>` — stream every `(key, value)` row of that table as NDJSON; 404 (still valid
/// NDJSON — one error object) when the name isn't live.
async fn read_table(state: SharedFold, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table_name();
    };
    let tables = state.pin().await;
    let Some(table) = tables.get(&name) else {
        return no_such_table(&name);
    };
    ndjson(StatusCode::OK, table_ndjson(table))
}

/// One fold table's rows as NDJSON - exactly what `GET /<table>` streams. Shared with the chart
/// route so a chart renders the read surface's rows rather than reading the store a second way.
fn table_ndjson(table: &Table<String, i64>) -> String {
    let mut body = String::new();
    for (key, value) in table.iter() {
        body.push_str(&format!(
            "{{\"key\":{},\"value\":{}}}\n",
            json_escape(key),
            value
        ));
    }
    body
}

/// `GET /<table>/chart.svg` - the table's read-surface rows as a hand-written SVG bar chart.
///
/// `x` and `y` name the fields to plot (default `key` and `value`, the fold face's own column
/// names); a field that is not on a row is a 400 naming the line, never a silently empty chart.
async fn chart_table(state: SharedFold, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table_name();
    };
    let tables = state.pin().await;
    let Some(table) = tables.get(&name) else {
        return no_such_table(&name);
    };
    let body = table_ndjson(table);
    let x = query_param(&req, "x").unwrap_or_else(|| "key".to_string());
    let y = query_param(&req, "y").unwrap_or_else(|| "value".to_string());
    match crate::viz::series_from_ndjson(&body, &x, &y) {
        Ok(series) => Response::new(StatusCode::OK, crate::viz::bar_chart_svg(&name, &series))
            .with_header(
                "content-type",
                crate::http_stack::header_value("image/svg+xml"),
            ),
        Err(error) => ndjson(
            StatusCode::BAD_REQUEST,
            format!("{{\"error\":{}}}\n", json_escape(&error)),
        ),
    }
}

/// `POST /<table>/ingest` — fold NDJSON rows (`{"key":"...","value":N}` per line) into the named
/// table via the sum monoid, creating it if it doesn't exist yet. Real proof this is a live fold:
/// two separate ingests of the same key sum, order-free (`ingest`'s own `stream_order_free` test,
/// now reachable from outside the process).
async fn ingest_table(state: SharedFold, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table_name();
    };
    let body = String::from_utf8_lossy(req.body()).into_owned();
    let rows: Vec<(String, i64)> = body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(parse_ingest_line)
        .collect();
    if rows.is_empty() && !body.trim().is_empty() {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"no parseable {\\\"key\\\":..,\\\"value\\\":..} lines\"}\n".to_string(),
        );
    }
    let rows_len = state
        .write(|tables| {
            let table = tables.entry(name.clone()).or_insert_with(Table::new);
            fold_group(table, rows, |a, b| a + b);
            table.len()
        })
        .await;
    ndjson(
        StatusCode::OK,
        format!(
            "{{\"table\":{},\"rows\":{}}}\n",
            json_escape(&name),
            rows_len
        ),
    )
}

// ── posting face — ingest / delete / drop, GET /<table>/search, .../search_prefix, .../bm25 ─────────────────────

// Never let a raw posting operation bypass a review's page and repository ACLs.
fn posting_param(req: &Request) -> Option<String> {
    table_param(req).filter(|name| !name.starts_with(crate::memory::review::PREFIX))
}

/// A JSON string literal for `s`, escaping every control character (the module's older `json_escape` leaves most of
/// them raw, which is not valid JSON and is not good enough for payloads that came from arbitrary pages).
fn json_str(s: &str) -> String {
    use wirefold::codec::syntax::{render_surface, Atom, Surface, SyntaxTerm};
    render_surface(&SyntaxTerm::B(Atom::Str(s.to_string())), Surface::Json)
}

#[allow(clippy::result_large_err)] // the handler's failure IS the HTTP Response it returns
fn lock_posting(
    state: &SharedPosting,
) -> Result<std::sync::MutexGuard<'_, PostingStore>, Response> {
    state.lock().map_err(|_| {
        ndjson(
            StatusCode::INTERNAL_SERVER_ERROR,
            "{\"error\":\"the posting store is poisoned by an earlier panic\"}\n".to_string(),
        )
    })
}

fn bad_request(msg: &str) -> Response {
    ndjson(
        StatusCode::BAD_REQUEST,
        format!("{{\"error\":{}}}\n", json_str(msg)),
    )
}

fn journal_failed(e: &std::io::Error) -> Response {
    ndjson(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!(
            "{{\"error\":{}}}\n",
            json_str(&format!(
                "the write was not journaled and was not applied: {e}"
            ))
        ),
    )
}

/// One NDJSON line as a JSON object's fields. Strict: it must be one object, with no repeated key.
fn object_fields(line: &str) -> Result<Vec<(String, wirefold::codec::syntax::SyntaxTerm)>, String> {
    use wirefold::codec::syntax::{parse_surface, Surface, SyntaxTerm};
    match parse_surface(Surface::Json, line) {
        Ok(SyntaxTerm::Bu(fields)) => {
            let mut seen = std::collections::BTreeSet::new();
            for (k, _) in &fields {
                if !seen.insert(k.as_str()) {
                    return Err(format!("repeated key {k:?}"));
                }
            }
            Ok(fields)
        }
        Ok(_) => Err("not a JSON object".to_string()),
        Err(e) => Err(format!("not valid JSON: {e:?}")),
    }
}

fn field_id(fields: &[(String, wirefold::codec::syntax::SyntaxTerm)]) -> Result<u64, String> {
    use wirefold::codec::syntax::{Atom, SyntaxTerm};
    match fields.iter().find(|(k, _)| k == "id") {
        Some((_, SyntaxTerm::B(Atom::Num(n)))) if n.bytes().all(|b| b.is_ascii_digit()) => {
            n.parse().map_err(|_| "id is too large".to_string())
        }
        Some(_) => Err("id must be a non-negative integer".to_string()),
        None => Err("missing id".to_string()),
    }
}

fn field_string(
    fields: &[(String, wirefold::codec::syntax::SyntaxTerm)],
    name: &str,
) -> Result<Option<String>, String> {
    use wirefold::codec::syntax::{Atom, SyntaxTerm};
    match fields.iter().find(|(k, _)| k == name) {
        Some((_, SyntaxTerm::B(Atom::Str(s)))) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{name} must be a string")),
        None => Ok(None),
    }
}

fn parse_posting_doc(line: &str) -> Result<PostingDoc, String> {
    let fields = object_fields(line)?;
    for (k, _) in &fields {
        if !matches!(k.as_str(), "id" | "text" | "payload") {
            return Err(format!("unknown field {k:?} (expected id, text, payload)"));
        }
    }
    let id = field_id(&fields)?;
    let text = field_string(&fields, "text")?.ok_or("missing text")?;
    let payload = field_string(&fields, "payload")?.unwrap_or_default();
    if text.len() > MAX_FIELD_BYTES || payload.len() > MAX_FIELD_BYTES {
        return Err(format!(
            "text and payload are limited to {MAX_FIELD_BYTES} bytes each"
        ));
    }
    Ok(PostingDoc { id, text, payload })
}

/// `POST /<table>/posting/ingest` — NDJSON `{"id":N,"text":"...","payload":"..."}` lines (`payload` optional, an opaque
/// string returned with a hit), upserted by id into that table (created if new). The request is all or nothing: a line
/// that is not valid, or a journal write that fails, rejects the whole request and applies none of it. When the store is
/// durable the documents are on disk before the `200`.
async fn ingest_posting(state: SharedPosting, req: Request) -> Response {
    let Some(name) = posting_param(&req) else {
        return missing_table_name();
    };
    let Ok(body) = std::str::from_utf8(req.body()) else {
        return bad_request("the body is not valid UTF-8");
    };
    let mut docs = Vec::new();
    for (n, line) in body
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        match parse_posting_doc(line) {
            Ok(d) => docs.push(d),
            Err(e) => return bad_request(&format!("line {}: {e}", n + 1)),
        }
    }
    if docs.len() > MAX_DOCS_PER_WRITE {
        return bad_request(&format!(
            "at most {MAX_DOCS_PER_WRITE} documents per request"
        ));
    }
    let written = docs.len();
    let mut store = match lock_posting(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match store.upsert(&name, docs) {
        Ok(total) => ndjson(
            StatusCode::OK,
            format!(
                "{{\"table\":{},\"docs\":{total},\"upserted\":{written}}}\n",
                json_str(&name)
            ),
        ),
        Err(e) => journal_failed(&e),
    }
}

/// `POST /<table>/posting/delete` — NDJSON `{"id":N}` lines; ids that are not in the table are ignored.
async fn delete_posting(state: SharedPosting, req: Request) -> Response {
    let Some(name) = posting_param(&req) else {
        return missing_table_name();
    };
    let Ok(body) = std::str::from_utf8(req.body()) else {
        return bad_request("the body is not valid UTF-8");
    };
    let mut ids = Vec::new();
    for (n, line) in body
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        let parsed = object_fields(line).and_then(|f| {
            if let Some((k, _)) = f.iter().find(|(k, _)| k != "id") {
                return Err(format!("unknown field {k:?} (expected id)"));
            }
            field_id(&f)
        });
        match parsed {
            Ok(id) => ids.push(id),
            Err(e) => return bad_request(&format!("line {}: {e}", n + 1)),
        }
    }
    if ids.len() > MAX_DOCS_PER_WRITE {
        return bad_request(&format!("at most {MAX_DOCS_PER_WRITE} ids per request"));
    }
    let mut store = match lock_posting(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match store.delete(&name, &ids) {
        Ok(Some((deleted, docs))) => ndjson(
            StatusCode::OK,
            format!(
                "{{\"table\":{},\"deleted\":{deleted},\"docs\":{docs}}}\n",
                json_str(&name)
            ),
        ),
        Ok(None) => no_such_table(&name),
        Err(e) => journal_failed(&e),
    }
}

/// `DELETE /<table>/posting` — drop the whole table.
async fn drop_posting(state: SharedPosting, req: Request) -> Response {
    let Some(name) = posting_param(&req) else {
        return missing_table_name();
    };
    let mut store = match lock_posting(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match store.drop_table(&name) {
        Ok(true) => ndjson(
            StatusCode::OK,
            format!("{{\"table\":{},\"dropped\":true}}\n", json_str(&name)),
        ),
        Ok(false) => no_such_table(&name),
        Err(e) => journal_failed(&e),
    }
}

/// `GET /<table>/search?q=<token>` — the ids whose text contains `q` as a whole (case-folded) token, read from the
/// cached `LXS3` segment (`PostingStore::member`). Membership only: no score. See `bm25` for ranked search.
async fn search_posting(state: SharedPosting, req: Request) -> Response {
    let Some(name) = posting_param(&req) else {
        return missing_table_name();
    };
    let Some(q) = query_param(&req, "q") else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing ?q=\"}\n".to_string(),
        );
    };
    let ids = match lock_posting(&state) {
        Ok(mut s) => s.member(&name, &q),
        Err(r) => return r,
    };
    let Some(ids) = ids else {
        return no_such_table(&name);
    };
    let Ok(ids) = ids else {
        return bad_request("the table's index did not open");
    };
    let mut body = String::new();
    for id in ids {
        body.push_str(&format!("{{\"id\":{id}}}\n"));
    }
    ndjson(StatusCode::OK, body)
}

/// `GET /<table>/search_prefix?q=<prefix>` — [`search_posting`]'s prefix form, via the same index's trie.
async fn search_prefix_posting(state: SharedPosting, req: Request) -> Response {
    let Some(name) = posting_param(&req) else {
        return missing_table_name();
    };
    let Some(q) = query_param(&req, "q") else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing ?q=\"}\n".to_string(),
        );
    };
    let ids = match lock_posting(&state) {
        Ok(mut s) => s.member_prefix(&name, &q),
        Err(r) => return r,
    };
    let Some(ids) = ids else {
        return no_such_table(&name);
    };
    let Ok(ids) = ids else {
        return bad_request("the table's index did not open");
    };
    let mut body = String::new();
    for id in ids {
        body.push_str(&format!("{{\"id\":{id}}}\n"));
    }
    ndjson(StatusCode::OK, body)
}

/// `GET /<table>/bm25?q=<text>&k=<n>&mode=or|and` — BM25-ranked hits, one NDJSON line each, best first:
/// `{"id":N,"score":S,"payload":"..."}`. `k` defaults to 10 and is capped at 1000; `mode=and` requires every query term
/// (default `or`: any term, scores add). `mode=auto` parses `+term`, `-term` and `"phrase"` in `q` and plans the query
/// (`all=1` makes bare terms required, `relax=1` reruns a short all-terms query as any-term); the `x-iotadb-plan`
/// response header says what ran. Phrases are not order-checked (no positions are stored) and the header says so. A query with no indexable term returns an empty body.
async fn bm25_posting(state: SharedPosting, req: Request) -> Response {
    let Some(name) = posting_param(&req) else {
        return missing_table_name();
    };
    let Some(q) = query_param(&req, "q") else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing ?q=\"}\n".to_string(),
        );
    };
    let k = match query_param(&req, "k") {
        None => 10,
        Some(v) => match v.parse::<usize>() {
            Ok(n) if (1..=1000).contains(&n) => n,
            _ => return bad_request("k must be an integer from 1 to 1000"),
        },
    };
    let mode = query_param(&req, "mode");
    let auto = mode.as_deref() == Some("auto");
    let all_terms = match mode.as_deref() {
        None | Some("or") | Some("auto") => false,
        Some("and") => true,
        Some(_) => return bad_request("mode must be or, and or auto"),
    };
    if auto {
        // The planner: operators in `q`, `all=1` makes bare terms required, `relax=1` reruns a short all-terms query as any-term.
        let flag = |n: &str| query_param(&req, n).is_some_and(|v| v == "1" || v == "true");
        let planned = match lock_posting(&state) {
            Ok(mut s) => s.bm25_planned(&name, &q, k, flag("all"), flag("relax")),
            Err(r) => return r,
        };
        return match planned {
            None => no_such_table(&name),
            Some(Err(e)) => bad_request(&e.to_string()),
            Some(Ok((hits, report))) => {
                let mut body = String::new();
                for h in hits {
                    body.push_str(&format!(
                        "{{\"id\":{},\"score\":{},\"payload\":{}}}\n",
                        h.id,
                        h.score,
                        json_str(&h.payload)
                    ));
                }
                let plan = format!(
                    "strategy={:?};relaxed={};phrase_unconfirmed={};scored={};total={}",
                    report.strategy,
                    report.relaxed,
                    report.phrase_unconfirmed,
                    report.postings_scored,
                    report.postings_total
                );
                ndjson(StatusCode::OK, body).with_header(
                    "x-iotadb-plan",
                    crate::http_stack::header_value(plan.as_str()),
                )
            }
        };
    }
    let result = match lock_posting(&state) {
        Ok(mut s) => s.bm25(&name, &q, k, all_terms),
        Err(r) => return r,
    };
    match result {
        None => no_such_table(&name),
        Some(Err(e)) => bad_request(&e.to_string()),
        Some(Ok(hits)) => {
            let mut body = String::new();
            for h in hits {
                body.push_str(&format!(
                    "{{\"id\":{},\"score\":{},\"payload\":{}}}\n",
                    h.id,
                    h.score,
                    json_str(&h.payload)
                ));
            }
            ndjson(StatusCode::OK, body)
        }
    }
}

// ── vector face — POST /<table>/vector/ingest, POST /<table>/nearest, POST .../k_nearest ──────

/// `POST /<table>/vector/ingest` — NDJSON `{"id":N,"vector":[0.1,0.2]}` lines appended to that
/// table's raw corpus.
async fn ingest_vector(state: SharedVector, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table_name();
    };
    let body = String::from_utf8_lossy(req.body()).into_owned();
    let rows: Vec<(u64, Vec<f32>)> = body
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| {
            Some((
                parse_u64_field(l, "\"id\":")?,
                parse_f32_array_field(l, "\"vector\":[")?,
            ))
        })
        .collect();
    if rows.is_empty() && !body.trim().is_empty() {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"no parseable {\\\"id\\\":..,\\\"vector\\\":[..]} lines\"}\n".to_string(),
        );
    }
    let points_len = state
        .write(|tables| tables.entry(name.clone()).or_default().append(rows))
        .await;
    ndjson(
        StatusCode::OK,
        format!(
            "{{\"table\":{},\"points\":{}}}\n",
            json_escape(&name),
            points_len
        ),
    )
}

/// `POST /<table>/nearest` — body is a bare JSON array (the query vector, e.g. `[0.1,0.2]`);
/// returns the nearest ingested id via the table's cached [`LshIndex`] (approximate above 256 points), built from its accumulated
/// points, or `{}` if the table has no points yet.
async fn nearest_vector(state: SharedVector, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table_name();
    };
    let body = String::from_utf8_lossy(req.body()).into_owned();
    let Some(query) = parse_query_vector(&body) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"body must be a JSON array of numbers, e.g. [0.1,0.2]\"}\n".to_string(),
        );
    };
    let tables = state.pin().await;
    let Some(table) = tables.get(&name) else {
        return no_such_table(&name);
    };
    if let Some(bad) = dimension_mismatch(&table.points, &query) {
        return bad;
    }
    let tree = table.index();
    match tree.nearest(&query) {
        Some(id) => ndjson(StatusCode::OK, format!("{{\"id\":{id}}}\n")),
        None => ndjson(StatusCode::OK, "{}\n".to_string()),
    }
}

/// `POST /<table>/k_nearest?k=N` — [`nearest_vector`]'s `k`-result form, closest first, one
/// `{"id":N}` line per result.
async fn k_nearest_vector(state: SharedVector, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table_name();
    };
    let k: usize = query_param(&req, "k")
        .and_then(|s| s.parse().ok())
        .unwrap_or(1);
    let body = String::from_utf8_lossy(req.body()).into_owned();
    let Some(query) = parse_query_vector(&body) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"body must be a JSON array of numbers, e.g. [0.1,0.2]\"}\n".to_string(),
        );
    };
    let tables = state.pin().await;
    let Some(table) = tables.get(&name) else {
        return no_such_table(&name);
    };
    if let Some(bad) = dimension_mismatch(&table.points, &query) {
        return bad;
    }
    let tree = table.index();
    let mut body = String::new();
    for id in tree.k_nearest(&query, k) {
        body.push_str(&format!("{{\"id\":{id}}}\n"));
    }
    ndjson(StatusCode::OK, body)
}

/// `LshIndex` indexes into `query` by every point's own dimension count — a mismatched query length
/// would panic deep in the tree walk instead of failing the request cleanly, so check it here,
/// once, before `LshIndex::build` ever runs. `pts` is stored `(id, vector)` (matching
/// [`SharedVector`]'s ingest order), the reverse of `LshIndex::build`'s own `(vector, id)`.
fn dimension_mismatch(pts: &[(u64, Vec<f32>)], query: &[f32]) -> Option<Response> {
    let dims = pts.first()?.1.len();
    (query.len() != dims).then(|| {
        ndjson(
            StatusCode::BAD_REQUEST,
            format!(
                "{{\"error\":\"query vector has {} dims, table has {dims}\"}}\n",
                query.len()
            ),
        )
    })
}

// ── stream · Log/ConsumerGroup · isolation+poison : the QUEUE face ────────────────────────────

/// `POST /<topic>/push` — append the request body's NDJSON lines (one job payload per line, each
/// expected to be well-formed JSON — the poison rule this whole face checks against) to `topic`'s
/// log, creating it if new. Every push is durable and ordered; nothing is dropped or reordered,
/// matching `Log::push`'s own append-only contract.
async fn push_stream(state: SharedStream, req: Request) -> Response {
    let Some(topic) = table_param(&req) else {
        return missing_table_name();
    };
    let body = String::from_utf8_lossy(req.body()).into_owned();
    let records: Vec<String> = body
        .lines()
        .map(str::to_string)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let n = records.len();
    let mut streams = state.lock().await;
    let log = streams.entry(topic).or_insert_with(Log::new);
    for record in records {
        log.push(record);
    }
    ndjson(
        StatusCode::OK,
        format!("{{\"pushed\":{n},\"log_len\":{}}}\n", log.len()),
    )
}

/// `POST /<topic>/poll?group=<name>` — read every record `group` hasn't already consumed from
/// `topic`'s log, splitting valid from poison (the JSON-shape check), and advance `group`'s offset
/// past everything just read — a poison record IS consumed (flagged, never silently dropped or
/// endlessly re-read), the same contract `ConsumerGroup::poll` proves. A group is created fresh
/// (offset 0) the first time it's named; every later poll from that same `(topic, group)` pair
/// continues from where it left off — this is the actual isolation guarantee (`group_isolated`)
/// reached over HTTP instead of held in a caller's local `ConsumerGroup` value.
async fn poll_stream(state: (SharedStream, SharedGroups), req: Request) -> Response {
    let (streams_state, groups_state) = state;
    let Some(topic) = table_param(&req) else {
        return missing_table_name();
    };
    let Some(group_name) = query_param(&req, "group") else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing ?group= query param\"}\n".to_string(),
        );
    };
    let streams = streams_state.lock().await;
    let Some(log) = streams.get(&topic) else {
        return no_such_table(&topic);
    };
    let mut groups = groups_state.lock().await;
    let group = groups
        .entry((topic.clone(), group_name.clone()))
        .or_insert_with(ConsumerGroup::new);
    let law = json_law();
    let Polled { valid, poison } = group.poll(log, &law);
    let mut body = String::new();
    for record in &valid {
        body.push_str(&format!(
            "{{\"kind\":\"valid\",\"record\":{}}}\n",
            json_raw_or_escaped(record)
        ));
    }
    for record in &poison {
        body.push_str(&format!(
            "{{\"kind\":\"poison\",\"record\":{}}}\n",
            json_escape(record)
        ));
    }
    ndjson(StatusCode::OK, body)
}

/// Embed `record` as a JSON response field: if it already looks like well-formed JSON (the common
/// case — a caller pushed a real job payload), splice it in raw so the response is a real nested
/// object/array, not a double-escaped string; otherwise fall back to `json_escape` (defensive only
/// — every record reaching this path already passed `looks_like_json` to be `valid`).
fn json_raw_or_escaped(record: &str) -> String {
    if looks_like_json(record) {
        record.trim().to_string()
    } else {
        json_escape(record)
    }
}

/// `GET /<topic>/status?group=<name>` — `{"log_len":N,"group_offset":M}`. `log_len` is every
/// record ever pushed (the durable total, matching what `push_stream` already reports); `M` is
/// that group's own offset (0 if the group hasn't polled yet) — a caller subtracts to get its own
/// "waiting" count, matching `getJobCounts`'s own per-consumer framing rather than one shared
/// number multiple independent groups would disagree about.
async fn status_stream(state: (SharedStream, SharedGroups), req: Request) -> Response {
    let (streams_state, groups_state) = state;
    let Some(topic) = table_param(&req) else {
        return missing_table_name();
    };
    let streams = streams_state.lock().await;
    let Some(log) = streams.get(&topic) else {
        return no_such_table(&topic);
    };
    let group_name = query_param(&req, "group");
    let offset = match &group_name {
        Some(g) => {
            let groups = groups_state.lock().await;
            groups
                .get(&(topic.clone(), g.clone()))
                .map(ConsumerGroup::offset)
                .unwrap_or(0)
        }
        None => 0,
    };
    ndjson(
        StatusCode::OK,
        format!("{{\"log_len\":{},\"group_offset\":{offset}}}\n", log.len()),
    )
}

/// `POST /<topic>/clear` — drop every record on the topic (a fresh, empty `Log`). Every consumer
/// group's offset naturally becomes moot (there's nothing left to be ahead of); left in place
/// rather than separately purged, so a group that polls again just sees zero new records, the same
/// outcome as if it had legitimately caught all the way up.
async fn clear_stream(state: SharedStream, req: Request) -> Response {
    let Some(topic) = table_param(&req) else {
        return missing_table_name();
    };
    let mut streams = state.lock().await;
    let removed = streams.get(&topic).map(Log::len).unwrap_or(0);
    streams.insert(topic, Log::new());
    ndjson(StatusCode::OK, format!("{{\"removed\":{removed}}}\n"))
}

/// Build the router over `state` — `Router::new().get(...)`, matching `opsfold::platform::http::router`'s
/// own shape (a plain function from shared state to a `monolith::Router`, no hidden global).
pub fn router(state: AppState) -> Router {
    router_with_sigv4(
        state,
        s3::SigV4Cred::from_env(),
        s3::require_sigv4_from_env(),
    )
}

/// [`router`] with the S3 gate's configuration passed in, so the gate's top-level placement can
/// be tested without process-global environment.
fn router_with_sigv4(
    state: AppState,
    sigv4_cred: Option<s3::SigV4Cred>,
    require_sigv4: bool,
) -> Router {
    macro_rules! bind {
        ($field:ident, $handler:expr) => {{
            let s = state.$field.clone();
            move |req: Request| {
                let s = s.clone();
                async move { $handler(s, req).await }
            }
        }};
    }
    let poll_state = (state.stream.clone(), state.stream_groups.clone());
    let status_state = (state.stream.clone(), state.stream_groups.clone());
    let router = Router::new()
        .nest("/code", codeface_http::router(state.lake.clone()))
        .get("/", bind!(fold, list_tables))
        .get("/:table", bind!(fold, read_table))
        .get("/:table/chart.svg", bind!(fold, chart_table))
        .post("/:table/ingest", bind!(fold, ingest_table))
        .post("/:table/posting/ingest", bind!(posting, ingest_posting))
        .post("/:table/posting/delete", bind!(posting, delete_posting))
        .route(
            Method::DELETE,
            "/:table/posting",
            bind!(posting, drop_posting),
        )
        .get("/:table/bm25", bind!(posting, bm25_posting))
        .get("/:table/search", bind!(posting, search_posting))
        .get(
            "/:table/search_prefix",
            bind!(posting, search_prefix_posting),
        )
        .post("/:table/events/append", bind!(events, events_http::append))
        .get("/:table/events", bind!(events, events_http::read))
        .get("/:table/events/head", bind!(events, events_http::head))
        .post("/:table/vector/ingest", bind!(vector, ingest_vector))
        .post("/:table/nearest", bind!(vector, nearest_vector))
        .post("/:table/k_nearest", bind!(vector, k_nearest_vector))
        .post("/:table/push", bind!(stream, push_stream))
        .post("/:table/poll", move |req: Request| {
            let s = poll_state.clone();
            async move { poll_stream(s, req).await }
        })
        .get("/:table/status", move |req: Request| {
            let s = status_state.clone();
            async move { status_stream(s, req).await }
        })
        .post("/:table/clear", bind!(stream, clear_stream))
        .nest(
            "/s3",
            match state.s3_dir {
                Some(dir) => s3::router_durable(state.lake, dir),
                None => s3::router(state.lake),
            },
        )
        .nest("/meili", meili::router(state.meili));
    // The SigV4 gate is applied to the whole router: a layer inside `.nest("/s3", ...)` is dropped.
    s3::sigv4_gate_with(router, sigv4_cred, require_sigv4)
}

/// Run the full HTTP surface on `addr`. The caller owns the tokio runtime, matching
/// `crate::http_stack::serve`'s own contract (and `opsfold::platform::http::serve`'s).
pub async fn serve<A: tokio::net::ToSocketAddrs>(
    addr: A,
    state: AppState,
) -> crate::http_stack::Result<()> {
    crate::http_stack::serve(addr, router(state)).await
}

/// Demo state for all three wire-served faces — the fold-face tables built via `group_sum` (as
/// before), plus one posting corpus and one vector corpus so `curl` has something to read from
/// every route immediately, not just the fold face.
pub fn demo_state() -> AppState {
    let mut fold = HashMap::new();
    fold.insert(
        "page_views".to_string(),
        group_sum([
            ("/".to_string(), 42),
            ("/pricing".into(), 7),
            ("/".into(), 3),
        ]),
    );
    fold.insert(
        "orders".to_string(),
        group_sum([("2026-07-01".to_string(), 5), ("2026-07-02".into(), 9)]),
    );

    // RAM-only demo corpus. A server with a data directory replaces this with its durable store.
    let mut posting = PostingStore::ephemeral();
    posting
        .upsert(
            "docs",
            vec![
                PostingDoc {
                    id: 1,
                    text: "the quick brown fox".into(),
                    payload: String::new(),
                },
                PostingDoc {
                    id: 2,
                    text: "the lazy dog sleeps".into(),
                    payload: String::new(),
                },
                PostingDoc {
                    id: 3,
                    text: "quick foxes are quick".into(),
                    payload: String::new(),
                },
            ],
        )
        .expect("an ephemeral store cannot fail to write");

    let mut vector = HashMap::new();
    vector.insert(
        "docs".to_string(),
        VectorTable::new(vec![
            (1u64, vec![0.0, 0.0]),
            (2u64, vec![1.0, 1.0]),
            (3u64, vec![0.1, 0.1]),
        ]),
    );

    let mut jobs = Log::new();
    jobs.push("{\"job\":\"send_email\"}".to_string());
    jobs.push("{\"job\":\"resize_image\"}".to_string());
    let mut stream = HashMap::new();
    stream.insert("jobs".to_string(), jobs);

    AppState {
        fold: Versioned::new(fold),
        posting: Arc::new(std::sync::Mutex::new(posting)),
        events: Arc::new(std::sync::Mutex::new(EventStore::unavailable())),
        vector: Versioned::new(vector),
        stream: Arc::new(Mutex::new(stream)),
        stream_groups: Arc::new(Mutex::new(HashMap::new())),
        lake: Versioned::new(Lorelake::new(64, 256, 4096)),
        s3_dir: None,
        meili: Arc::new(Mutex::new(HashMap::new())),
    }
}

/// Keep the test listener bound from address allocation through serving. Dropping an ephemeral
/// reservation and then rebinding permits another concurrent test to take the same port.
#[cfg(test)]
pub(crate) async fn test_server(
    state: AppState,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind the HTTP test listener");
    let addr = listener.local_addr().expect("the listener address");
    let app = router(state);
    let task = tokio::spawn(async move {
        loop {
            let (stream, peer) = listener.accept().await.expect("accept a test connection");
            tokio::spawn(servelet_h1::serve_connection(
                stream,
                app.clone(),
                Some(peer),
            ));
        }
    });
    (addr, task)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_stack::Client;

    /// The `nearest` index is built once per table version: a second query reuses it, a write to the table drops it,
    /// and a write to another table leaves it alone.
    #[tokio::test]
    async fn the_vector_index_is_reused_until_the_table_is_written() {
        let state: SharedVector = Versioned::new(HashMap::new());
        state
            .write(|t| {
                t.entry("a".into())
                    .or_default()
                    .append(vec![(1, vec![0.0, 0.0]), (2, vec![1.0, 1.0])])
            })
            .await;
        state
            .write(|t| {
                t.entry("b".into())
                    .or_default()
                    .append(vec![(7, vec![5.0, 5.0])])
            })
            .await;
        let first = state.pin().await.get("a").unwrap().index();
        let second = state.pin().await.get("a").unwrap().index();
        assert!(
            Arc::ptr_eq(&first, &second),
            "the second query reuses the built index"
        );
        state
            .write(|t| {
                t.entry("b".into())
                    .or_default()
                    .append(vec![(8, vec![6.0, 6.0])])
            })
            .await;
        let after_other_write = state.pin().await.get("a").unwrap().index();
        assert!(
            Arc::ptr_eq(&first, &after_other_write),
            "a write to table b keeps table a's index"
        );
        state
            .write(|t| {
                t.entry("a".into())
                    .or_default()
                    .append(vec![(3, vec![0.1, 0.1])])
            })
            .await;
        let rebuilt = state.pin().await.get("a").unwrap().index();
        assert!(
            !Arc::ptr_eq(&first, &rebuilt),
            "a write to table a invalidates its index"
        );
        assert_eq!(
            rebuilt.nearest(&[0.12, 0.12]),
            Some(3),
            "and the rebuilt index sees the new point"
        );
    }

    fn empty_state() -> AppState {
        AppState {
            fold: Versioned::new(HashMap::new()),
            posting: Arc::new(std::sync::Mutex::new(PostingStore::ephemeral())),
            events: Arc::new(std::sync::Mutex::new(EventStore::unavailable())),
            vector: Versioned::new(HashMap::new()),
            stream: Arc::new(Mutex::new(HashMap::new())),
            stream_groups: Arc::new(Mutex::new(HashMap::new())),
            lake: Versioned::new(Lorelake::new(64, 256, 4096)),
            s3_dir: None,
            meili: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[tokio::test]
    async fn list_and_read_over_real_http() {
        let state = demo_state();
        let (addr, _server) = test_server(state.clone()).await;

        let base = format!("http://{addr}");
        let client = Client::new();

        let listing = client.get(&base).send().await.unwrap();
        assert_eq!(listing.status(), StatusCode::OK);
        let listing_body = listing.text().await.unwrap();
        assert!(listing_body.contains("\"table\":\"page_views\""));
        assert!(listing_body.contains("\"table\":\"orders\""));

        let rows = client
            .get(format!("{base}/page_views"))
            .send()
            .await
            .unwrap();
        assert_eq!(rows.status(), StatusCode::OK);
        let rows_body = rows.text().await.unwrap();
        // "/" got 42 + 3 = 45, folded — the SAME incremental-sum invariant `lib.rs`'s own
        // `column_fold_sums_per_group` test proves, now read back over the wire.
        assert!(rows_body.contains("\"key\":\"/\",\"value\":45"));
        assert!(rows_body.contains("\"key\":\"/pricing\",\"value\":7"));

        let missing = client
            .get(format!("{base}/no_such_table"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_chart_renders_from_the_read_surface_rows() {
        let state = demo_state();
        let (addr, _server) = test_server(state.clone()).await;

        let base = format!("http://{addr}");
        let client = Client::new();

        let chart = client
            .get(format!("{base}/page_views/chart.svg"))
            .send()
            .await
            .unwrap();
        assert_eq!(chart.status(), StatusCode::OK);
        assert_eq!(
            chart
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("image/svg+xml"),
            "the chart is served as an SVG, not as NDJSON"
        );
        let svg = chart.text().await.unwrap();
        assert!(svg.starts_with("<svg ") && svg.trim_end().ends_with("</svg>"));
        // The same rows `GET /page_views` streams: "/" folded to 45 and "/pricing" at 7.
        assert!(
            svg.contains("data-label=\"/\" data-value=\"45\""),
            "the folded row is plotted: {svg}"
        );
        assert!(svg.contains("data-label=\"/pricing\" data-value=\"7\""));

        // A field the rows do not carry is a 400 naming it, not an empty chart.
        let bad = client
            .get(format!("{base}/page_views/chart.svg?y=missing"))
            .send()
            .await
            .unwrap();
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
        assert!(bad.text().await.unwrap().contains("no field `missing`"));

        // A table that is not live is the read surface's own 404.
        let missing = client
            .get(format!("{base}/no_such_table/chart.svg"))
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn ingest_folds_incrementally_over_real_http() {
        let state = empty_state();
        let (addr, _server) = test_server(state.clone()).await;

        let base = format!("http://{addr}");
        let client = Client::new();

        // no such table yet
        let before = client.get(format!("{base}/clicks")).send().await.unwrap();
        assert_eq!(before.status(), StatusCode::NOT_FOUND);

        // first shard
        let r1 = client
            .post(format!("{base}/clicks/ingest"))
            .body("{\"key\":\"buy\",\"value\":2}\n{\"key\":\"view\",\"value\":10}\n")
            .send()
            .await
            .unwrap();
        assert_eq!(r1.status(), StatusCode::OK);

        // second shard, out of order vs a one-shot fold, same key repeated
        let r2 = client
            .post(format!("{base}/clicks/ingest"))
            .body("{\"key\":\"buy\",\"value\":5}\n{\"key\":\"buy\",\"value\":1}\n")
            .send()
            .await
            .unwrap();
        assert_eq!(r2.status(), StatusCode::OK);

        let after = client.get(format!("{base}/clicks")).send().await.unwrap();
        assert_eq!(after.status(), StatusCode::OK);
        let body = after.text().await.unwrap();
        // 2 + 5 + 1 = 8, folded across two separate HTTP requests -- the streaming_law's
        // "ingest after ingest equals one folded stream" claim, now exercised over the wire.
        assert!(body.contains("\"key\":\"buy\",\"value\":8"));
        assert!(body.contains("\"key\":\"view\",\"value\":10"));
    }

    /// **The real proof for the fold face's confirmed gap** (`iotadb/http.rs`'s `SharedFold` used
    /// to be `Arc<Mutex<HashMap<...>>>`): pin the table map exactly as `list_tables`/`read_table`
    /// now do, run a real, independent ingest to genuine completion (not "probably interleaved" —
    /// `.await`ed to done), and only then read through the pinned snapshot. A `Mutex`-based design
    /// would make this trivially consistent too (nothing could run concurrently at all); the
    /// actual claim being tested is that the PINNED snapshot stays fixed even though the live
    /// store has since moved on — proven by comparing it against a fresh pin of the same store.
    #[tokio::test]
    async fn a_pinned_fold_snapshot_never_sees_a_completed_concurrent_ingest() {
        let state = empty_state();
        state
            .fold
            .write(|tables| {
                let table = tables
                    .entry("clicks".to_string())
                    .or_insert_with(Table::new);
                fold_group(table, [("buy".to_string(), 2)], |a, b| a + b);
            })
            .await;

        // Read start: pin the table map, exactly as `read_table` does.
        let pinned = state.fold.pin().await;

        // An independent ingest runs to full completion, awaited to done, strictly after the pin.
        let fold_state = state.fold.clone();
        tokio::spawn(async move {
            fold_state
                .write(|tables| {
                    let table = tables
                        .entry("clicks".to_string())
                        .or_insert_with(Table::new);
                    fold_group(table, [("buy".to_string(), 100)], |a, b| a + b);
                })
                .await;
        })
        .await
        .unwrap();

        // The pinned snapshot still reads the value as of pin time...
        let pinned_value = *pinned
            .get("clicks")
            .unwrap()
            .get(&"buy".to_string())
            .unwrap();
        assert_eq!(
            pinned_value, 2,
            "a pinned snapshot must not see a write that completed after it pinned"
        );

        // ...while a FRESH pin proves the ingest genuinely landed on the live store.
        let fresh = state.fold.pin().await;
        let fresh_value = *fresh
            .get("clicks")
            .unwrap()
            .get(&"buy".to_string())
            .unwrap();
        assert_eq!(fresh_value, 102);
    }

    #[tokio::test]
    async fn posting_ingest_and_search_over_real_http() {
        let state = empty_state();
        let (addr, _server) = test_server(state.clone()).await;

        let base = format!("http://{addr}");
        let client = Client::new();

        // no such table yet
        let before = client
            .get(format!("{base}/articles/search?q=quick"))
            .send()
            .await
            .unwrap();
        assert_eq!(before.status(), StatusCode::NOT_FOUND);

        let ingest = client
            .post(format!("{base}/articles/posting/ingest"))
            .body("{\"id\":1,\"text\":\"the quick brown fox\"}\n{\"id\":2,\"text\":\"the lazy dog\"}\n{\"id\":3,\"text\":\"quick quick quick\"}\n")
            .send()
            .await
            .unwrap();
        assert_eq!(ingest.status(), StatusCode::OK);
        assert!(ingest.text().await.unwrap().contains("\"docs\":3"));

        let hits = client
            .get(format!("{base}/articles/search?q=quick"))
            .send()
            .await
            .unwrap();
        assert_eq!(hits.status(), StatusCode::OK);
        let hits_body = hits.text().await.unwrap();
        assert!(hits_body.contains("\"id\":1"));
        assert!(hits_body.contains("\"id\":3"));
        assert!(!hits_body.contains("\"id\":2"));

        let prefix_hits = client
            .get(format!("{base}/articles/search_prefix?q=qui"))
            .send()
            .await
            .unwrap();
        let prefix_body = prefix_hits.text().await.unwrap();
        assert!(prefix_body.contains("\"id\":1"));
        assert!(prefix_body.contains("\"id\":3"));

        let none = client
            .get(format!("{base}/articles/search?q=nonexistent"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            none.text().await.unwrap(),
            "",
            "a query with no hits returns an empty (still 200) NDJSON body"
        );
    }

    #[tokio::test]
    async fn bm25_auto_mode_plans_operators_and_reports_what_it_ran_over_real_http() {
        let state = empty_state();
        let (addr, _server) = test_server(state.clone()).await;
        let base = format!("http://{addr}");
        let client = Client::new();
        client
            .post(format!("{base}/pages/posting/ingest"))
            .body("{\"id\":1,\"text\":\"quick brown fox\"}\n{\"id\":2,\"text\":\"quick lazy dog\"}\n{\"id\":3,\"text\":\"lazy brown cat\"}\n")
            .send()
            .await
            .unwrap();
        let ids = |body: &str| -> Vec<u64> {
            body.lines()
                .filter_map(|l| {
                    l.split("\"id\":")
                        .nth(1)?
                        .split(|c: char| !c.is_ascii_digit())
                        .next()?
                        .parse()
                        .ok()
                })
                .collect()
        };
        // `+quick -lazy`: required and excluded terms, URL-encoded.
        let r = client
            .get(format!("{base}/pages/bm25?mode=auto&q=%2Bquick+-lazy"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let plan = r
            .headers()
            .get("x-iotadb-plan")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(
            plan.contains("relaxed=false") && plan.contains("phrase_unconfirmed=false"),
            "{plan}"
        );
        assert_eq!(ids(&r.text().await.unwrap()), vec![1], "quick without lazy");
        // A phrase is answered as its words and the header says so.
        let r = client
            .get(format!("{base}/pages/bm25?mode=auto&q=%22brown+fox%22"))
            .send()
            .await
            .unwrap();
        let plan = r
            .headers()
            .get("x-iotadb-plan")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(plan.contains("phrase_unconfirmed=true"), "{plan}");
        assert_eq!(ids(&r.text().await.unwrap()), vec![1]);
        // A short all-terms query relaxes on request.
        let r = client
            .get(format!(
                "{base}/pages/bm25?mode=auto&all=1&relax=1&k=5&q=quick+brown+dog"
            ))
            .send()
            .await
            .unwrap();
        let plan = r
            .headers()
            .get("x-iotadb-plan")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        assert!(plan.contains("relaxed=true"), "{plan}");
        assert_eq!(ids(&r.text().await.unwrap()).len(), 3);
        // The default modes are unchanged and carry no plan header.
        let r = client
            .get(format!("{base}/pages/bm25?q=quick"))
            .send()
            .await
            .unwrap();
        assert!(r.headers().get("x-iotadb-plan").is_none());
        let r = client
            .get(format!("{base}/pages/bm25?mode=nope&q=quick"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn bm25_upsert_delete_and_drop_over_real_http() {
        let state = empty_state();
        let (addr, _server) = test_server(state.clone()).await;
        let base = format!("http://{addr}");
        let client = Client::new();

        let ingest = client
            .post(format!("{base}/pages/posting/ingest"))
            .body("{\"id\":1,\"text\":\"the quick brown fox\",\"payload\":\"{\\\"url\\\":\\\"a\\\"}\"}\n{\"id\":2,\"text\":\"the lazy dog\"}\n{\"id\":3,\"text\":\"quick quick quick\",\"payload\":\"tab\\there\\nnew \\u00e9\"}\n")
            .send()
            .await
            .unwrap();
        assert_eq!(ingest.status(), StatusCode::OK);
        let ingest_body = ingest.text().await.unwrap();
        assert!(
            ingest_body.contains("\"docs\":3") && ingest_body.contains("\"upserted\":3"),
            "{ingest_body}"
        );

        let ranked = client
            .get(format!("{base}/pages/bm25?q=quick&k=5"))
            .send()
            .await
            .unwrap();
        assert_eq!(ranked.status(), StatusCode::OK);
        let ranked_body = ranked.text().await.unwrap();
        let lines: Vec<&str> = ranked_body.lines().collect();
        assert_eq!(lines.len(), 2, "{ranked_body}");
        assert!(
            lines[0].starts_with("{\"id\":3,"),
            "doc 3 has quick three times: {ranked_body}"
        );
        assert!(
            lines[0].contains("\"payload\":\"tab\\there\\nnew é\""),
            "payload survives JSON escaping: {}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("{\"id\":1,")
                && lines[1].contains("\"payload\":\"{\\\"url\\\":\\\"a\\\"}\""),
            "{}",
            lines[1]
        );

        let and = client
            .get(format!("{base}/pages/bm25?q=quick+fox&mode=and"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(and.lines().count(), 1, "{and}");
        assert!(and.starts_with("{\"id\":1,"));

        // Upsert by id replaces the text.
        let up = client
            .post(format!("{base}/pages/posting/ingest"))
            .body("{\"id\":2,\"text\":\"a quick change\"}\n")
            .send()
            .await
            .unwrap();
        assert!(
            up.text().await.unwrap().contains("\"docs\":3"),
            "same id does not add a document"
        );
        let after = client
            .get(format!("{base}/pages/bm25?q=lazy"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(after, "", "the replaced text is gone");

        // Delete.
        let del = client
            .post(format!("{base}/pages/posting/delete"))
            .body("{\"id\":3}\n{\"id\":99}\n")
            .send()
            .await
            .unwrap();
        let del_body = del.text().await.unwrap();
        assert!(
            del_body.contains("\"deleted\":1") && del_body.contains("\"docs\":2"),
            "{del_body}"
        );
        let no_table = client
            .post(format!("{base}/nope/posting/delete"))
            .body("{\"id\":1}\n")
            .send()
            .await
            .unwrap();
        assert_eq!(no_table.status(), StatusCode::NOT_FOUND);

        // Bad parameters and bad lines are refused, and a bad line applies nothing from its request.
        for bad in ["bm25?q=x&k=0", "bm25?q=x&k=abc", "bm25?q=x&mode=xor"] {
            assert_eq!(
                client
                    .get(format!("{base}/pages/{bad}"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                StatusCode::BAD_REQUEST,
                "{bad}"
            );
        }
        assert_eq!(
            client
                .get(format!("{base}/pages/bm25"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        let mixed = client
            .post(format!("{base}/pages/posting/ingest"))
            .body("{\"id\":50,\"text\":\"fresh\"}\nnot json\n")
            .send()
            .await
            .unwrap();
        assert_eq!(mixed.status(), StatusCode::BAD_REQUEST);
        assert!(mixed.text().await.unwrap().contains("line 2"));
        assert_eq!(
            client
                .get(format!("{base}/pages/bm25?q=fresh"))
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "",
            "line 1 was not applied"
        );
        for bad_doc in [
            "{\"id\":-1,\"text\":\"x\"}",
            "{\"id\":1.5,\"text\":\"x\"}",
            "{\"id\":1}",
            "{\"id\":1,\"text\":3}",
            "{\"id\":1,\"id\":2,\"text\":\"x\"}",
            "{\"id\":1,\"text\":\"x\",\"extra\":1}",
        ] {
            let r = client
                .post(format!("{base}/pages/posting/ingest"))
                .body(format!("{bad_doc}\n"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{bad_doc}");
        }

        // Drop.
        let drop = client
            .delete(format!("{base}/pages/posting"))
            .send()
            .await
            .unwrap();
        assert_eq!(drop.status(), StatusCode::OK);
        assert_eq!(
            client
                .get(format!("{base}/pages/bm25?q=quick"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn vector_ingest_and_nearest_over_real_http() {
        let state = empty_state();
        let (addr, _server) = test_server(state.clone()).await;

        let base = format!("http://{addr}");
        let client = Client::new();

        let before = client
            .post(format!("{base}/embeddings/nearest"))
            .body("[0.0,0.0]")
            .send()
            .await
            .unwrap();
        assert_eq!(before.status(), StatusCode::NOT_FOUND);

        let ingest = client
            .post(format!("{base}/embeddings/vector/ingest"))
            .body("{\"id\":1,\"vector\":[0.0,0.0]}\n{\"id\":2,\"vector\":[10.0,10.0]}\n{\"id\":3,\"vector\":[0.2,0.2]}\n")
            .send()
            .await
            .unwrap();
        assert_eq!(ingest.status(), StatusCode::OK);
        assert!(ingest.text().await.unwrap().contains("\"points\":3"));

        let nearest = client
            .post(format!("{base}/embeddings/nearest"))
            .body("[0.3,0.3]")
            .send()
            .await
            .unwrap();
        assert_eq!(nearest.status(), StatusCode::OK);
        assert_eq!(nearest.text().await.unwrap(), "{\"id\":3}\n");

        let k = client
            .post(format!("{base}/embeddings/k_nearest?k=2"))
            .body("[0.0,0.0]")
            .send()
            .await
            .unwrap();
        assert_eq!(k.status(), StatusCode::OK);
        assert_eq!(
            k.text().await.unwrap(),
            "{\"id\":1}\n{\"id\":3}\n",
            "id 1 (dist 0) then id 3 (dist 0.08), before id 2"
        );
    }

    #[tokio::test]
    async fn push_then_poll_reads_new_records_in_order_over_real_http() {
        let state = empty_state();
        let (addr, _server) = test_server(state.clone()).await;

        let base = format!("http://{addr}");
        let client = Client::new();

        // no such topic yet
        let before = client
            .post(format!("{base}/jobs/poll?group=worker1"))
            .send()
            .await
            .unwrap();
        assert_eq!(before.status(), StatusCode::NOT_FOUND);

        let push = client
            .post(format!("{base}/jobs/push"))
            .body("{\"job\":\"a\"}\n{\"job\":\"b\"}\n")
            .send()
            .await
            .unwrap();
        assert_eq!(push.status(), StatusCode::OK);
        assert!(push.text().await.unwrap().contains("\"pushed\":2"));

        let poll = client
            .post(format!("{base}/jobs/poll?group=worker1"))
            .send()
            .await
            .unwrap();
        assert_eq!(poll.status(), StatusCode::OK);
        let body = poll.text().await.unwrap();
        assert!(body.contains("\"kind\":\"valid\",\"record\":{\"job\":\"a\"}"));
        assert!(body.contains("\"kind\":\"valid\",\"record\":{\"job\":\"b\"}"));

        // this group's offset advanced — same group, same topic, no new records
        let poll_again = client
            .post(format!("{base}/jobs/poll?group=worker1"))
            .send()
            .await
            .unwrap();
        assert_eq!(poll_again.text().await.unwrap(), "");

        // a DIFFERENT group is isolated — it still sees both records from the start
        // (`group_isolated`: an unrelated group's poll history never moves this one)
        let other_group = client
            .post(format!("{base}/jobs/poll?group=worker2"))
            .send()
            .await
            .unwrap();
        let other_body = other_group.text().await.unwrap();
        assert!(other_body.contains("\"job\":\"a\""));
        assert!(other_body.contains("\"job\":\"b\""));
    }

    #[tokio::test]
    async fn poison_records_are_isolated_not_dropped_over_real_http() {
        let state = empty_state();
        let (addr, _server) = test_server(state.clone()).await;

        let base = format!("http://{addr}");
        let client = Client::new();

        client
            .post(format!("{base}/jobs/push"))
            .body("{\"job\":\"good\"}\nnot even close to json\n{\"job\":\"also_good\"}\n")
            .send()
            .await
            .unwrap();

        let poll = client
            .post(format!("{base}/jobs/poll?group=w"))
            .send()
            .await
            .unwrap();
        let body = poll.text().await.unwrap();
        assert!(body.contains("\"kind\":\"valid\",\"record\":{\"job\":\"good\"}"));
        assert!(body.contains("\"kind\":\"valid\",\"record\":{\"job\":\"also_good\"}"));
        assert!(
            body.contains("\"kind\":\"poison\""),
            "the malformed line must be reported, not silently dropped: {body}"
        );

        // the poison record was still CONSUMED (offset advanced past it) — a second poll from the
        // same group sees nothing new, matching `ConsumerGroup::poll`'s own contract
        let poll_again = client
            .post(format!("{base}/jobs/poll?group=w"))
            .send()
            .await
            .unwrap();
        assert_eq!(poll_again.text().await.unwrap(), "");
    }
}

#[cfg(test)]
mod sigv4_wiring_tests {
    use super::*;
    use crate::s3::sigv4_test_support::{cred, request};

    fn plain(method: Method, path: &str) -> Request {
        Request::new(method, format!("http://s3.local{path}").parse().unwrap())
    }

    #[tokio::test]
    async fn the_top_level_router_gates_the_s3_face() {
        let r = router_with_sigv4(demo_state(), Some(cred()), true);
        // Unsigned is refused, in the plain spelling and in the empty-segment spelling the
        // router also accepts (//s3 reaches the same nested routes).
        for path in ["/s3/isolated/obj", "//s3/isolated/obj"] {
            assert_eq!(
                r.handle(plain(Method::GET, path)).await.status(),
                StatusCode::FORBIDDEN,
                "unsigned {path}"
            );
        }
        // Signed is admitted and reaches the real S3 handlers.
        assert_eq!(
            r.handle(request(Method::PUT, "/s3/isolated/obj", b"sealed"))
                .await
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            r.handle(request(Method::GET, "/s3/isolated/obj", b""))
                .await
                .status(),
            StatusCode::OK
        );
        // A non-S3 route is not gated.
        assert_ne!(
            r.handle(plain(Method::GET, "/")).await.status(),
            StatusCode::FORBIDDEN
        );
    }
}

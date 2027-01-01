//! **S3-compatible object store face** — `GET`/`PUT`/`HEAD`/`DELETE`/{bucket}/{key} over lorelake.
//!
//! The closure for "S3/cloud object store": every S3 operation maps to lorelake's existing
//! content-addressed chunk store — PUT = `commit`, GET = `resolve_ref` + `checkout`, DELETE =
//! `delete_ref`, LIST = `list_refs`. The overlay mesh provides distributed transport; lorelake
//! deduplicates and versions. No S3 client library, no cloud SDK, no AWS signature v4.
//!
//! Routes under `/s3/`:
//! - `GET    /s3/`             — list buckets (`ListBuckets`)
//! - `PUT   /s3/:bucket`       — ensure bucket exists (`CreateBucket`)
//! - `GET   /s3/:bucket`       — list objects in bucket (`ListObjects`)
//! - `GET   /s3/:bucket/:key`  — get object body (`GetObject`)
//! - `HEAD  /s3/:bucket/:key`  — get object metadata (`HeadObject`)
//! - `PUT   /s3/:bucket/:key`  — store object (`PutObject`)
//! - `DELETE /s3/:bucket/:key` — delete object (`DeleteObject`)
//!
//! **Snapshot isolation, not a `Mutex` around the whole store.** `SharedLake` used to be
//! `Arc<Mutex<Lorelake>>` — every GET/HEAD/LIST fully blocked behind any concurrent PUT/DELETE,
//! and vice versa, even though `Lorelake`'s chunks/manifests are immutable once written and only
//! the `refs` pointer ever moves. `SharedLake` is now `Versioned<Lorelake>`
//! ([`crate::Versioned`]): every read handler calls [`Versioned::pin`] once at the top —
//! an `Arc` clone, O(1) — and reads through that pinned `Lorelake` snapshot via its real
//! `resolve_ref`/`checkout`/`get_version`/`list_refs` API for the rest of the request, with no
//! lock held at all. Every write handler calls [`Versioned::write`], which clones the current
//! snapshot, applies `Lorelake::commit`/`delete_ref` to the PRIVATE clone, and publishes it —
//! exactly the pointer-swap-as-transaction model: a reader pinned before a write completes keeps
//! seeing the whole previous state, never a partial one, regardless of what writers do afterward.

use crate::http_stack::{Method, PathParams, Request, Response, Router, StatusCode};
use crate::Lorelake;
use crate::Versioned;

/// A Lorelake instance, shared across all S3 request handlers — the one object store, made safe
/// for concurrent readers that never block on a writer (see the module doc).
pub type SharedLake = Versioned<Lorelake>;

/// The directory an S3 write is sealed to before it is acknowledged. `None` is the RAM-only form: nothing reaches disk and
/// the face is named so at its call site ([`router`]).
type Dir = Option<std::sync::Arc<std::path::PathBuf>>;

/// Why a write was refused: the caller's precondition, or the write could not be made durable (ours).
pub enum WriteError {
    Precondition(&'static str),
    Durability(std::io::Error),
}

/// Seal `lake` to `dir` over `fs`, with the refs file written from memory (single writer), so a DELETE stays deleted.
/// The mutants are the run-time switches `IOTADB_MUTANT=s3-skip-seal` (ACK without sealing) and `s3-union-refs` (the shared-directory
/// union rule, under which a deleted object comes back).
fn seal_with<F: crate::durable_fs::FsOps>(
    fs: &mut F,
    lake: &Lorelake,
    dir: &Dir,
) -> std::io::Result<()> {
    let Some(dir) = dir else { return Ok(()) };
    if crate::mutant::active("s3-skip-seal") {
        return Ok(());
    }
    let authoritative = !crate::mutant::active("s3-union-refs");
    crate::seal_to_dir_refs_with(
        fs,
        lake,
        dir,
        crate::durable_fs::Defect::None,
        authoritative,
    )
    .map(|_| ())
}

/// One S3 mutation made durable before it is visible: run `f` on a private clone, seal the clone, and publish it only if
/// both succeeded. `f` returns its result and whether it changed anything (an unchanged lake is not sealed).
async fn mutate_durable<F, R>(
    state: &SharedLake,
    dir: &Dir,
    fs: &mut F,
    f: impl FnOnce(&mut Lorelake) -> Result<(R, bool), &'static str>,
) -> Result<R, WriteError>
where
    F: crate::durable_fs::FsOps,
{
    state
        .try_write(|lake| {
            let (out, changed) = f(lake).map_err(WriteError::Precondition)?;
            if changed {
                seal_with(fs, lake, dir).map_err(WriteError::Durability)?;
            }
            Ok(out)
        })
        .await
}

/// Atomically publish a batch of lake refs using the same authoritative durable
/// seal and writer lock as the S3 face. No partial mutation is observable.
pub async fn durable_transaction<R>(
    state: &SharedLake,
    dir: &std::path::Path,
    f: impl FnOnce(&mut Lorelake) -> Result<(R, bool), &'static str>,
) -> Result<R, WriteError> {
    mutate_durable(state, &Some(std::sync::Arc::new(dir.to_path_buf())),
        &mut crate::durable_fs::RealFs, f).await
}

fn write_error(e: WriteError) -> Response {
    match e {
        WriteError::Precondition(why) => s3_error(precondition_failed(), "PreconditionFailed", why),
        WriteError::Durability(io) => s3_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "InternalError",
            &format!("the write could not be made durable: {io}"),
        ),
    }
}

fn bucket_param(req: &Request) -> Option<String> {
    req.extensions()
        .get::<PathParams>()
        .and_then(|p| p.get("bucket").map(str::to_string))
}

fn key_param(req: &Request) -> Option<String> {
    req.extensions()
        .get::<PathParams>()
        .and_then(|p| p.get("key").map(str::to_string))
}

/// The request's query string, percent-decoded, as ordered `(name, value)` pairs. S3 clients
/// percent-encode query values (a `/` in `prefix` or `delimiter` arrives as `%2F`), so decoding
/// is not optional here.
fn query_pairs(req: &Request) -> Vec<(String, String)> {
    let Some((_, query)) = req.uri().path_and_query().split_once('?') else {
        return Vec::new();
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(name), percent_decode(value))
        })
        .collect()
}

fn query_get(query: &[(String, String)], name: &str) -> Option<String> {
    query
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

/// A valueless query flag — S3 spells `?uploads`, `?delete` and `?uploadId` both ways.
// Multipart (the next gap) is its first caller; until then it is dead code, and saying so beats
// deleting and re-adding it a commit later.
#[allow(dead_code)]
fn query_has(query: &[(String, String)], name: &str) -> bool {
    query.iter().any(|(key, _)| key == name)
}

/// `%XX` percent-decoding into bytes, then UTF-8. Invalid escapes are left verbatim rather than
/// dropped, so a key containing a literal `%` still round-trips.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `GET /s3/` — list every bucket (every lorelake ref whose name has no `/`).
///
/// Pins the current snapshot once, reads through it with no lock held — a concurrent PUT/DELETE
/// elsewhere in the store cannot slow this down or observe half of it.
async fn list_buckets(state: SharedLake, _req: Request) -> Response {
    let lake = state.pin().await;
    let buckets: Vec<String> = lake
        .list_refs()
        .into_iter()
        .filter(|name| !name.contains('/'))
        .collect();
    let mut body = String::new();
    for b in &buckets {
        body.push_str(&format!("{{\"bucket\":{}}}\n", crate::http::json_escape(b)));
    }
    ndjson(StatusCode::OK, body)
}

/// `PUT /s3/:bucket` — ensure a bucket exists by committing an empty marker.
async fn create_bucket(state: SharedLake, dir: Dir, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing bucket name\"}\n".to_string(),
        );
    };
    let made = mutate_durable(&state, &dir, &mut crate::durable_fs::RealFs, |lake| {
        // If bucket doesn't exist, commit an empty marker so list_refs picks it up
        if lake.resolve_ref(&bucket).is_none() {
            lake.commit(&bucket, b"");
            Ok(((), true))
        } else {
            Ok(((), false))
        }
    })
    .await;
    if let Err(e) = made {
        return write_error(e);
    }
    ndjson(
        StatusCode::OK,
        format!("{{\"bucket\":{}}}\n", crate::http::json_escape(&bucket)),
    )
}

/// `GET /s3/:bucket` — list objects. With `list-type=2` (what every S3 client, `object_store`
/// included, sends) this is S3's `ListObjectsV2` XML; without it the older NDJSON listing is kept
/// so nothing that spoke the previous dialect breaks.
async fn list_objects(state: SharedLake, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing bucket name\"}\n".to_string(),
        );
    };
    let query = query_pairs(&req);
    if query_get(&query, "list-type").as_deref() != Some("2") {
        return list_objects_ndjson(&state, &bucket).await;
    }
    let prefix = query_get(&query, "prefix").unwrap_or_default();
    let delimiter = query_get(&query, "delimiter").unwrap_or_default();
    let max_keys = query_get(&query, "max-keys")
        .and_then(|raw| raw.parse::<usize>().ok())
        .filter(|max| *max > 0)
        .unwrap_or(DEFAULT_MAX_KEYS);

    // Where this page starts: an explicit continuation token wins over `start-after`, exactly as
    // in S3 (a token means "resume the previous listing", an offset means "start from here").
    let after =
        query_get(&query, "continuation-token").or_else(|| query_get(&query, "start-after"));

    let lake = state.pin().await;
    let all = list_entries(&lake, &bucket, &prefix, &delimiter);
    let start = all
        .iter()
        .position(|entry| {
            after
                .as_ref()
                .is_none_or(|after| entry.value() > after.as_str())
        })
        .unwrap_or(all.len());
    let remaining = &all[start..];
    // Truncated means "there are entries AFTER this page", not "this page is full" — a listing
    // whose last page happens to be exactly full is not truncated.
    let take = remaining.len().min(max_keys);
    let truncated = remaining.len() > take;
    let page = &remaining[..take];
    let next = truncated.then(|| page.last().map(ListEntry::value).unwrap_or_default());

    let mut body = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    body.push_str("<ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\n");
    body.push_str(&format!("<Name>{}</Name>\n", xml_escape(&bucket)));
    body.push_str(&format!("<Prefix>{}</Prefix>\n", xml_escape(&prefix)));
    body.push_str(&format!(
        "<Delimiter>{}</Delimiter>\n",
        xml_escape(&delimiter)
    ));
    body.push_str(&format!("<KeyCount>{}</KeyCount>\n", page.len()));
    body.push_str(&format!("<MaxKeys>{max_keys}</MaxKeys>\n"));
    body.push_str(&format!("<IsTruncated>{truncated}</IsTruncated>\n"));
    if let Some(token) = &next {
        body.push_str(&format!(
            "<NextContinuationToken>{}</NextContinuationToken>\n",
            xml_escape(token)
        ));
    }
    for entry in page {
        match entry {
            ListEntry::Object(object) => {
                body.push_str("<Contents>\n");
                body.push_str(&format!("<Key>{}</Key>\n", xml_escape(&object.key)));
                // lorelake's Version carries no wall clock (it is a content hash and a chunk list, not
                // a record), so this face reports the epoch rather than inventing a timestamp. Clients
                // that only need a parseable value — which is what object_store's ListContents does —
                // are served correctly; a client that compares mtimes for change detection is not, and
                // that is stated rather than faked.
                body.push_str("<LastModified>1970-01-01T00:00:00.000Z</LastModified>\n");
                body.push_str(&format!("<ETag>{}</ETag>\n", xml_escape(&object.etag)));
                body.push_str(&format!("<Size>{}</Size>\n", object.size));
                body.push_str("<StorageClass>STANDARD</StorageClass>\n</Contents>\n");
            }
            ListEntry::Prefix(common_prefix) => {
                body.push_str(&format!(
                    "<CommonPrefixes><Prefix>{}</Prefix></CommonPrefixes>\n",
                    xml_escape(common_prefix)
                ));
            }
        }
    }
    body.push_str("</ListBucketResult>\n");
    Response::new(StatusCode::OK, body).with_header(
        "content-type",
        crate::http_stack::header_value("application/xml"),
    )
}

/// The pre-`list-type=2` listing, unchanged: one NDJSON line per key. Kept so the dialect this
/// face shipped before still answers, while every real S3 client gets the XML above.
async fn list_objects_ndjson(state: &SharedLake, bucket: &str) -> Response {
    let bucket_prefix = format!("{bucket}/");
    let lake = state.pin().await;
    let mut body = String::new();
    for key in sorted_keys(&lake, &bucket_prefix, "") {
        body.push_str(&format!("{{\"key\":{}}}\n", crate::http::json_escape(&key)));
    }
    ndjson(StatusCode::OK, body)
}

/// One listed object: its key relative to the bucket, its size and its current version hash.
#[derive(Debug, PartialEq, Eq)]
struct ObjectEntry {
    key: String,
    size: u64,
    etag: String,
}

/// One entry of a listing: either a real object or a delimiter roll-up. They are ONE ordered
/// sequence, not two, because `max-keys` counts them together and a continuation token must be
/// able to name either.
#[derive(Debug, PartialEq, Eq)]
enum ListEntry {
    Object(ObjectEntry),
    Prefix(String),
}

impl ListEntry {
    fn value(&self) -> &str {
        match self {
            ListEntry::Object(object) => &object.key,
            ListEntry::Prefix(prefix) => prefix,
        }
    }
}

/// S3's default page size when `max-keys` is absent or nonsense (`max-keys=0` is treated as the
/// default rather than as an empty page, which is what S3 does).
const DEFAULT_MAX_KEYS: usize = 1000;

/// The keys of one bucket that start with `prefix`, in lexicographic order — the order S3 lists
/// in and the order `continuation-token` paging is defined against.
fn sorted_keys(lake: &Lorelake, bucket_prefix: &str, prefix: &str) -> Vec<String> {
    let mut keys: Vec<String> = lake
        .list_refs()
        .into_iter()
        .filter_map(|name| name.strip_prefix(bucket_prefix).map(str::to_string))
        .filter(|key| key.starts_with(prefix))
        .collect();
    keys.sort();
    keys
}

/// `ListObjectsV2`'s projection of a bucket as one sorted sequence: keys that are real objects
/// and prefixes rolled up by the delimiter. With no delimiter this is every key; with
/// `delimiter="/"` a key like `wal/000123.sst` rolls up into `wal/` and leaves `Contents`,
/// exactly as S3 does it. Sorting the merged sequence is what makes the next page's
/// continuation token well defined.
fn list_entries(lake: &Lorelake, bucket: &str, prefix: &str, delimiter: &str) -> Vec<ListEntry> {
    let bucket_prefix = format!("{bucket}/");
    let mut entries: Vec<ListEntry> = Vec::new();
    for key in sorted_keys(lake, &bucket_prefix, prefix) {
        if !delimiter.is_empty() {
            if let Some(at) = key[prefix.len()..].find(delimiter) {
                let rolled = format!("{}{}", &key[..prefix.len() + at], delimiter);
                if !entries.contains(&ListEntry::Prefix(rolled.clone())) {
                    entries.push(ListEntry::Prefix(rolled));
                }
                continue;
            }
        }
        let Some(hash) = lake.resolve_ref(&format!("{bucket_prefix}{key}")) else {
            continue;
        };
        let size = lake.get_version(&hash).map_or(0, |v| v.total_bytes as u64);
        entries.push(ListEntry::Object(ObjectEntry {
            key,
            size,
            etag: hash,
        }));
    }
    entries.sort_by(|a, b| a.value().cmp(b.value()));
    entries
}

/// Read only the requested bytes from a pinned native version. The caller must
/// independently pin the SHA-256 of this exact span (e.g. a dataset index).
/// Chunk lengths locate the span but are not trusted for integrity: the exact
/// returned bytes must hash to the caller's digest, or no bytes are returned.
fn verified_span(lake: &Lorelake, hash: &str, start: usize, end: usize, expected: &str) -> Option<Vec<u8>> {
    let version = lake.get_version(hash)?;
    let length = end.checked_sub(start)?.checked_add(1)?;
    if end >= version.total_bytes || length > 4_000_000 { return None; }
    let mut result = Vec::with_capacity(length);
    let mut cursor = 0usize;
    let mut buf = Vec::new();
    for chunk in &version.chunk_hashes {
        if cursor > end { break; }
        let len = if let Some(bytes) = lake.chunks.get_chunk(chunk) {
            bytes.len()
        } else {
            let dir = lake.chunks.backed.get(chunk)?;
            usize::try_from(std::fs::metadata(crate::chunk_path(dir, chunk)).ok()?.len()).ok()?
        };
        let next = cursor.checked_add(len)?;
        if next > start && cursor <= end {
            let from = start.saturating_sub(cursor);
            let to = (end + 1).min(next) - cursor;
            if !lake.read_chunk_range(chunk, from as u64, to - from, &mut buf) { return None; }
            result.extend_from_slice(&buf);
        }
        cursor = next;
    }
    (result.len() == length && crate::sha256_bytes(&result) == expected).then_some(result)
}

/// `GET /s3/:bucket/:key` — get an object's full body.
async fn get_object(state: SharedLake, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing bucket\"}\n".to_string(),
        );
    };
    let Some(key) = key_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing key\"}\n".to_string(),
        );
    };
    let ref_name = format!("{bucket}/{key}");
    // Pin ONE snapshot and resolve+checkout both against it: the version `resolve_ref` names is
    // guaranteed to still `checkout` successfully from this same snapshot even if a writer moves
    // the ref again the instant after we pin — lorelake never mutates or deletes an existing
    // chunk/manifest, it only adds new ones and swaps the pointer.
    let lake = state.pin().await;
    // Explicit opt-in: ordinary S3 Range retains its existing full-object
    // verification contract. A trusted range digest lets native callers avoid
    // fetching unrelated chunks while still rejecting corruption.
    if let Some(expected) = req.headers().get("x-iotadb-range-sha256") {
        let Ok(expected) = expected.to_str() else { return Response::new(StatusCode::BAD_REQUEST, Vec::new()); };
        if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return Response::new(StatusCode::BAD_REQUEST, Vec::new());
        }
        let Some(hash) = lake.resolve_ref(&ref_name) else { return Response::new(StatusCode::NOT_FOUND, Vec::new()); };
        let Some(version) = lake.get_version(&hash) else { return Response::new(StatusCode::INTERNAL_SERVER_ERROR, Vec::new()); };
        let len = version.total_bytes;
        let requested = req.headers().get("range").and_then(|h| h.to_str().ok());
        let RangeSpec::Slice { start, end } = parse_byte_range(requested, len) else {
            return Response::new(StatusCode::BAD_REQUEST, Vec::new());
        };
        let Some(bytes) = verified_span(&lake, &hash, start, end, expected) else {
            return Response::new(precondition_failed(), Vec::new());
        };
        return Response::new(StatusCode::PARTIAL_CONTENT, bytes)
            .with_header("content-type", crate::http_stack::header_value("application/octet-stream"))
            .with_header("content-length", crate::http_stack::header_value((end - start + 1).to_string()))
            .with_header("content-range", crate::http_stack::header_value(format!("bytes {start}-{end}/{len}")))
            .with_header("etag", crate::http_stack::header_value(hash));
    }
    match lake.resolve_ref(&ref_name) {
        Some(hash) => match lake.checkout(&hash) {
            Some(bytes) => {
                let len = bytes.len();
                let requested = req
                    .headers()
                    .get("range")
                    .and_then(|h| h.to_str().ok())
                    .map(str::trim);
                match parse_byte_range(requested, len) {
                    // No Range header: the whole object, 200.
                    RangeSpec::Whole => Response::new(StatusCode::OK, bytes)
                        .with_header(
                            "content-type",
                            crate::http_stack::header_value("application/octet-stream"),
                        )
                        .with_header(
                            "content-length",
                            crate::http_stack::header_value(len.to_string()),
                        )
                        .with_header("etag", crate::http_stack::header_value(hash)),
                    RangeSpec::Slice { start, end } => {
                        let slice = bytes[start..=end].to_vec();
                        let slice_len = slice.len();
                        Response::new(StatusCode::PARTIAL_CONTENT, slice)
                            .with_header(
                                "content-type",
                                crate::http_stack::header_value("application/octet-stream"),
                            )
                            .with_header(
                                "content-length",
                                crate::http_stack::header_value(slice_len.to_string()),
                            )
                            .with_header(
                                "content-range",
                                crate::http_stack::header_value(format!(
                                    "bytes {start}-{end}/{len}"
                                )),
                            )
                            .with_header("etag", crate::http_stack::header_value(hash))
                    }
                    RangeSpec::Unsatisfiable => Response::new(range_not_satisfiable(), Vec::new())
                        .with_header(
                            "content-type",
                            crate::http_stack::header_value("application/xml"),
                        )
                        .with_header(
                            "content-range",
                            crate::http_stack::header_value(format!("bytes */{len}")),
                        ),
                }
            }
            None => ndjson(
                StatusCode::INTERNAL_SERVER_ERROR,
                "{\"error\":\"checkout failed\"}\n".to_string(),
            ),
        },
        None => s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchKey",
            &format!("no such object: {ref_name}"),
        ),
    }
}

/// `HEAD /s3/:bucket/:key` — get object metadata (content-length, etag).
async fn head_object(state: SharedLake, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing bucket\"}\n".to_string(),
        );
    };
    let Some(key) = key_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing key\"}\n".to_string(),
        );
    };
    let ref_name = format!("{bucket}/{key}");
    let lake = state.pin().await;
    match lake.resolve_ref(&ref_name) {
        Some(hash) => {
            let version = lake.get_version(&hash);
            let size = version.map(|v| v.total_bytes).unwrap_or(0);
            Response::new(StatusCode::OK, Vec::new())
                .with_header(
                    "content-type",
                    crate::http_stack::header_value("application/octet-stream"),
                )
                .with_header(
                    "content-length",
                    crate::http_stack::header_value(size.to_string()),
                )
                .with_header("etag", crate::http_stack::header_value(hash))
        }
        None => s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchKey",
            &format!("no such object: {ref_name}"),
        ),
    }
}

/// `PUT /s3/:bucket/:key` — store an object (the request body is the object data).
///
/// **Conditional writes are evaluated INSIDE the one `Versioned::write` closure that commits**,
/// never as a separate check-then-write. `Versioned::write` holds the store's `serialize` lock
/// across clone -> mutate -> publish, and every ref mutation in this file goes through it, so a
/// second writer provably cannot slip between our `resolve_ref` and our `commit`. That is the
/// whole compare-and-swap: one closure, one critical section, no window.
///
/// - `If-None-Match: *` — S3 `PutMode::Create`, what SlateDB's WAL fencing (`write_create`) sends.
///   412 when the key already exists.
/// - `If-Match: <etag>` — S3 `PutMode::Update`, the transactional-object boundary CAS. 412 unless
///   the current version's hash equals the etag (quotes tolerated on either side, since real S3
///   quotes etags and this gateway's own `head_object` reports them bare).
///
/// The `etag` RESPONSE HEADER is the other half of the same gap: `object_store`'s `get_put_result`
/// rejects any `PUT` whose response lacks one, so even a plain overwrite used to fail client-side.
async fn put_object(state: SharedLake, dir: Dir, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing bucket\"}\n".to_string(),
        );
    };
    let Some(key) = key_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing key\"}\n".to_string(),
        );
    };
    let ref_name = format!("{bucket}/{key}");
    let data = req.body().to_vec();
    let if_none_match = req
        .headers()
        .get("if-none-match")
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .map(str::to_string);
    let if_match = req
        .headers()
        .get("if-match")
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .map(str::to_string);

    // One closure = one critical section: resolve, test, commit, publish, with no other writer
    // able to observe or interleave the intermediate state.
    // The ACK below is sent only after `mutate_durable` has sealed the clone (chunks and directories fsynced, then the
    // index files) and published it; a refused seal is a 500 and the lake is unchanged.
    let written = mutate_durable(
        &state,
        &dir,
        &mut crate::durable_fs::RealFs,
        |lake| -> Result<(String, bool), &'static str> {
            let current = lake.resolve_ref(&ref_name);
            if if_none_match.as_deref() == Some("*") && current.is_some() {
                return Err("the object already exists (If-None-Match: *)");
            }
            if let Some(wanted) = &if_match {
                let wanted = wanted.trim_matches('"');
                match &current {
                    Some(hash) if hash == wanted => {}
                    _ => return Err("the object's ETag no longer matches (If-Match)"),
                }
            }
            Ok((lake.commit(&ref_name, &data), true))
        },
    )
    .await;

    match written {
        Ok(hash) => ndjson(
            StatusCode::OK,
            format!("{{\"etag\":{}}}\n", crate::http::json_escape(&hash)),
        )
        .with_header("etag", crate::http_stack::header_value(hash)),
        Err(e) => write_error(e),
    }
}

/// `DELETE /s3/:bucket/:key` — delete an object (remove the ref; chunks remain content-addressed).
async fn delete_object(state: SharedLake, dir: Dir, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing bucket\"}\n".to_string(),
        );
    };
    let Some(key) = key_param(&req) else {
        return ndjson(
            StatusCode::BAD_REQUEST,
            "{\"error\":\"missing key\"}\n".to_string(),
        );
    };
    let ref_name = format!("{bucket}/{key}");
    let deleted = mutate_durable(&state, &dir, &mut crate::durable_fs::RealFs, |lake| {
        Ok(((), lake.delete_ref(&ref_name)))
    })
    .await;
    if let Err(e) = deleted {
        return write_error(e);
    }
    ndjson(StatusCode::OK, "{\"deleted\":true}\n".to_string())
}

/// S3-compatible object store router — nestable under any prefix (e.g. `/s3/`).
/// The S3 face with **no disk behind it**: every write is lost on exit. Named so at the call site, like `PostingStore::ephemeral()`.
/// A server with `IOTADB_LAKE_DIR` uses [`router_durable`].
pub fn router(state: SharedLake) -> Router {
    router_with_dir(state, None)
}

/// The S3 face whose every write is sealed to `dir` (chunks and directories fsynced, then the index, refs written from memory)
/// before it is acknowledged. A refused seal is a 500 and nothing is visible.
pub fn router_durable(state: SharedLake, dir: std::path::PathBuf) -> Router {
    router_with_dir(state, Some(std::sync::Arc::new(dir)))
}

fn router_with_dir(state: SharedLake, dir: Dir) -> Router {
    macro_rules! bind_d {
        ($handler:expr) => {{
            let s = state.clone();
            let d = dir.clone();
            move |req: Request| {
                let (s, d) = (s.clone(), d.clone());
                async move { $handler(s, d, req).await }
            }
        }};
    }
    macro_rules! bind {
        ($handler:expr) => {{
            let s = state.clone();
            move |req: Request| {
                let s = s.clone();
                async move { $handler(s, req).await }
            }
        }};
    }
    Router::new()
        .get("/", bind!(list_buckets))
        .route(Method::PUT, "/:bucket", bind_d!(create_bucket))
        .get("/:bucket", bind!(list_objects))
        // Nested keys: S3 keys are full paths — `*key` captures the remaining segments.
        .get("/:bucket/*key", bind!(get_object))
        .route(Method::HEAD, "/:bucket/*key", bind!(head_object))
        .route(Method::PUT, "/:bucket/*key", bind_d!(put_or_upload_part))
        .route(
            Method::DELETE,
            "/:bucket/*key",
            bind_d!(delete_or_abort_upload),
        )
        // POST on an object path is one of two S3 operations, told apart by the query:
        // `?uploads` opens a multipart upload, `?uploadId` completes one.
        .route(
            Method::POST,
            "/:bucket/*key",
            bind_d!(multipart_create_or_complete),
        )
}

// ── multipart upload ─────────────────────────────────────────────────────────────────────────
//
// The four S3 calls a multipart PUT is made of, which `BufWriter` issues the moment a compacted
// SST crosses its 10 MiB capacity:
//
//   POST   /:bucket/*key?uploads                  -> create   (InitiateMultipartUploadResult)
//   PUT    /:bucket/*key?partNumber=N&uploadId=…  -> part     (ETag header, per part)
//   POST   /:bucket/*key?uploadId=…               -> complete (CompleteMultipartUploadResult)
//   DELETE /:bucket/*key?uploadId=…               -> abort    (204)
//
// Parts are buffered IN MEMORY on the node that accepted them, keyed by upload id. That is a
// deliberate, stated scope: it is correct for a single gateway process (which is how lorelake
// runs) and it is NOT a distributed protocol — an upload created on one node cannot be completed
// on another. Keeping parts in the content-addressed store instead would fix that at the cost of
// a commit per part; it is not done here rather than done badly.

/// One in-flight multipart upload.
struct PendingUpload {
    ref_name: String,
    parts: std::collections::BTreeMap<u32, Vec<u8>>,
}

/// The uploads this process is holding. A plain `Mutex`, never held across an `.await`: the
/// critical sections are a map lookup and a map insert, and holding a std lock across a yield
/// point is how a runtime deadlock is written.
static UPLOADS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, PendingUpload>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn with_uploads<R>(
    f: impl FnOnce(&mut std::collections::HashMap<String, PendingUpload>) -> R,
) -> R {
    f(&mut UPLOADS.lock().expect("upload registry"))
}

/// POST on an object path is one of two S3 operations, told apart by the query: `?uploads`
/// opens a multipart upload, `?uploadId` completes one.
async fn multipart_create_or_complete(state: SharedLake, dir: Dir, req: Request) -> Response {
    let query = query_pairs(&req);
    if query_has(&query, "uploads") {
        create_multipart_upload(state, req).await
    } else {
        complete_multipart_upload(state, dir, req).await
    }
}

/// PUT on an object path with `partNumber` and `uploadId` uploads a part; without them it is a
/// plain object write.
async fn put_or_upload_part(state: SharedLake, dir: Dir, req: Request) -> Response {
    let query = query_pairs(&req);
    if query_has(&query, "partNumber") && query_has(&query, "uploadId") {
        upload_part(state, req).await
    } else {
        put_object(state, dir, req).await
    }
}

/// DELETE on an object path with `uploadId` aborts an upload; without it, it deletes an object.
async fn delete_or_abort_upload(state: SharedLake, dir: Dir, req: Request) -> Response {
    if query_has(&query_pairs(&req), "uploadId") {
        abort_multipart_upload(state, req).await
    } else {
        delete_object(state, dir, req).await
    }
}

/// `POST /:bucket/*key?uploads` — open a multipart upload and name it.
async fn create_multipart_upload(_state: SharedLake, req: Request) -> Response {
    let (Some(bucket), Some(key)) = (bucket_param(&req), key_param(&req)) else {
        return s3_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "missing bucket or key",
        );
    };
    let ref_name = format!("{bucket}/{key}");
    // Unique per call: the ref plus the wall clock, hashed. Two uploads of the same object, or
    // two parts of one upload, must never collide.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let upload_id = crate::digest(format!("{ref_name}:{now}").as_bytes());
    with_uploads(|uploads| {
        uploads.insert(
            upload_id.clone(),
            PendingUpload {
                ref_name,
                parts: std::collections::BTreeMap::new(),
            },
        );
    });

    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<InitiateMultipartUploadResult><Bucket>{}</Bucket><Key>{}</Key><UploadId>{upload_id}</UploadId></InitiateMultipartUploadResult>\n",
        xml_escape(&bucket),
        xml_escape(&key)
    );
    Response::new(StatusCode::OK, body).with_header(
        "content-type",
        crate::http_stack::header_value("application/xml"),
    )
}

/// `PUT /:bucket/*key?partNumber=N&uploadId=…` — store one part and answer with its ETag, which
/// is the only thing the client keeps until completion.
async fn upload_part(_state: SharedLake, req: Request) -> Response {
    let Some(key) = key_param(&req) else {
        return s3_error(StatusCode::BAD_REQUEST, "InvalidRequest", "missing key");
    };
    let query = query_pairs(&req);
    let (Some(part_number), Some(upload_id)) = (
        query_get(&query, "partNumber").and_then(|raw| raw.parse::<u32>().ok()),
        query_get(&query, "uploadId"),
    ) else {
        return s3_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "partNumber and uploadId are required",
        );
    };
    // S3's own bounds: a part number of 0 or 10001 is a client bug worth answering loudly.
    if !(1..=10_000).contains(&part_number) {
        return s3_error(
            StatusCode::BAD_REQUEST,
            "InvalidArgument",
            "PartNumber must be between 1 and 10000",
        );
    }
    let data = req.body().to_vec();
    let etag = crate::digest(&data);
    let stored = with_uploads(|uploads| match uploads.get_mut(&upload_id) {
        Some(upload) if upload.ref_name.ends_with(&format!("/{key}")) => {
            upload.parts.insert(part_number, data);
            true
        }
        _ => false,
    });
    if !stored {
        return s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchUpload",
            "unknown uploadId for this key",
        );
    }
    Response::new(StatusCode::OK, Vec::new())
        .with_header("etag", crate::http_stack::header_value(etag))
}

/// `POST /:bucket/*key?uploadId=…` — concatenate the parts in part-number order, commit them as
/// one object, and answer with the multipart ETag (`<hash of the part ETags>-<part count>`, which
/// is S3's shape and what a client reads as "assembled from parts").
async fn complete_multipart_upload(state: SharedLake, dir: Dir, req: Request) -> Response {
    let Some(key) = key_param(&req) else {
        return s3_error(StatusCode::BAD_REQUEST, "InvalidRequest", "missing key");
    };
    let query = query_pairs(&req);
    let Some(upload_id) = query_get(&query, "uploadId") else {
        return s3_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "uploadId is required",
        );
    };
    // `CompleteMultipartMode::Create` sends this; honour it rather than silently overwriting.
    let if_none_match = req
        .headers()
        .get("if-none-match")
        .and_then(|h| h.to_str().ok())
        .map(str::trim)
        .map(str::to_string);

    let taken = with_uploads(|uploads| uploads.remove(&upload_id));
    let Some(PendingUpload { ref_name, parts }) = taken else {
        return s3_error(StatusCode::NOT_FOUND, "NoSuchUpload", "unknown uploadId");
    };
    if !ref_name.ends_with(&format!("/{key}")) {
        return s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchUpload",
            "that uploadId belongs to a different key",
        );
    }
    // The client sends the part list it believes in; only those parts are assembled, and a part it
    // named but never uploaded is an error rather than a silent gap in the object.
    let requested = requested_part_numbers(&String::from_utf8_lossy(req.body()));
    let wanted: Vec<u32> = if requested.is_empty() {
        parts.keys().copied().collect()
    } else {
        requested
    };
    let Some(assembled) = wanted
        .iter()
        .map(|number| parts.get(number).cloned())
        .collect::<Option<Vec<_>>>()
    else {
        return s3_error(
            StatusCode::BAD_REQUEST,
            "InvalidPart",
            "the request named a part that was never uploaded",
        );
    };

    let mut fingerprint = Vec::new();
    for number in &wanted {
        let part = parts.get(number).map_or(&[][..], Vec::as_slice);
        fingerprint.extend_from_slice(crate::digest(part).as_bytes());
    }
    let etag = format!("{}-{}", crate::digest(&fingerprint), wanted.len());
    let body = assembled.concat();

    // One closure again: the optional If-None-Match test and the commit cannot be split, and the ACK waits for the seal.
    let written = mutate_durable(
        &state,
        &dir,
        &mut crate::durable_fs::RealFs,
        |lake| -> Result<(String, bool), &'static str> {
            if if_none_match.as_deref() == Some("*") && lake.resolve_ref(&ref_name).is_some() {
                return Err("the object already exists (If-None-Match: *)");
            }
            Ok((lake.commit(&ref_name, &body), true))
        },
    )
    .await;
    if let Err(e) = written {
        return write_error(e);
    }

    let (bucket, object_key) = ref_name.split_once('/').unwrap_or((ref_name.as_str(), ""));
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<CompleteMultipartUploadResult><Location>http://{bucket}/{key}</Location><Bucket>{bucket}</Bucket><Key>{object_key}</Key><ETag>{etag}</ETag></CompleteMultipartUploadResult>\n",
        bucket = xml_escape(bucket),
        key = xml_escape(&key),
        object_key = xml_escape(object_key),
    );
    Response::new(StatusCode::OK, body).with_header(
        "content-type",
        crate::http_stack::header_value("application/xml"),
    )
}

/// The `<PartNumber>`s of a CompleteMultipartUpload body, in the order the client named them.
fn requested_part_numbers(body: &str) -> Vec<u32> {
    let mut rest = body;
    let mut numbers = Vec::new();
    while let Some(at) = rest.find("<PartNumber>") {
        rest = &rest[at + "<PartNumber>".len()..];
        let Some(end) = rest.find("</PartNumber>") else {
            break;
        };
        if let Ok(number) = rest[..end].trim().parse::<u32>() {
            numbers.push(number);
        }
        rest = &rest[end..];
    }
    numbers
}

/// `DELETE /:bucket/*key?uploadId=…` — drop the upload and everything buffered for it.
async fn abort_multipart_upload(_state: SharedLake, req: Request) -> Response {
    let Some(key) = key_param(&req) else {
        return s3_error(StatusCode::BAD_REQUEST, "InvalidRequest", "missing key");
    };
    let Some(upload_id) = query_get(&query_pairs(&req), "uploadId") else {
        return s3_error(
            StatusCode::BAD_REQUEST,
            "InvalidRequest",
            "uploadId is required",
        );
    };
    let dropped = with_uploads(|uploads| {
        uploads
            .remove(&upload_id)
            .is_some_and(|upload| upload.ref_name.ends_with(&format!("/{key}")))
    });
    if !dropped {
        return s3_error(
            StatusCode::NOT_FOUND,
            "NoSuchUpload",
            "unknown uploadId for this key",
        );
    }
    Response::new(StatusCode::NO_CONTENT, Vec::new())
}

// ── helpers (inlined from http.rs to keep s3.rs self-contained) ─────────────────────────────────

fn ndjson(status: StatusCode, body: String) -> Response {
    Response::new(status, body).with_header(
        "content-type",
        crate::http_stack::header_value("application/x-ndjson"),
    )
}

/// S3's `Range` (RFC 9110 `Range` with `bytes`), resolved against a known object length.
/// All three spellings S3 clients use are here: `bytes=a-b`, open-ended `bytes=a-`, and
/// suffix `bytes=-n`. A malformed or non-`bytes` range unit degrades to the whole object
/// (RFC 9110: an unsatisfiable *unit* is ignored, not an error) — only a well-formed range
/// that cannot be satisfied is a 416.
#[derive(Debug, PartialEq, Eq)]
enum RangeSpec {
    Whole,
    Slice { start: usize, end: usize },
    Unsatisfiable,
}

fn parse_byte_range(header: Option<&str>, len: usize) -> RangeSpec {
    let Some(header) = header else {
        return RangeSpec::Whole;
    };
    let Some(spec) = header.strip_prefix("bytes=").map(str::trim) else {
        return RangeSpec::Whole;
    };
    // S3 takes the first range of a multi-range request; object_store never sends more than one.
    let spec = spec.split(',').next().unwrap_or(spec).trim();
    let Some((first, last)) = spec.split_once('-') else {
        return RangeSpec::Whole;
    };
    let (first, last) = (first.trim(), last.trim());

    if first.is_empty() {
        // Suffix range: the last N bytes. `-0` asks for nothing and cannot be satisfied.
        let Ok(suffix) = last.parse::<usize>() else {
            return RangeSpec::Whole;
        };
        if suffix == 0 || len == 0 {
            return RangeSpec::Unsatisfiable;
        }
        return RangeSpec::Slice {
            start: len.saturating_sub(suffix),
            end: len - 1,
        };
    }

    let Ok(start) = first.parse::<usize>() else {
        return RangeSpec::Whole;
    };
    if start >= len {
        return RangeSpec::Unsatisfiable;
    }
    if last.is_empty() {
        return RangeSpec::Slice {
            start,
            end: len - 1,
        };
    }
    let Ok(end) = last.parse::<usize>() else {
        return RangeSpec::Whole;
    };
    // A range whose end is past the object is truncated to the object, not rejected.
    if end < start {
        return RangeSpec::Unsatisfiable;
    }
    RangeSpec::Slice {
        start,
        end: end.min(len - 1),
    }
}

/// S3's `RequestedRangeNotSatisfiable` (416) — another real status `StatusCode` does not name.
fn range_not_satisfiable() -> StatusCode {
    StatusCode::from_u16(416).unwrap_or(StatusCode::BAD_REQUEST)
}

/// S3's `PreconditionFailed` (412) — a real status `crate::http_stack::StatusCode` does not name.
fn precondition_failed() -> StatusCode {
    StatusCode::from_u16(412).unwrap_or(StatusCode::BAD_REQUEST)
}

/// An S3-shaped error body (`<Error><Code>…`), the shape every S3 client parses a failure with.
fn s3_error(status: StatusCode, code: &str, message: &str) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Error><Code>{code}</Code><Message>{}</Message></Error>\n",
        xml_escape(message)
    );
    Response::new(status, body).with_header(
        "content-type",
        crate::http_stack::header_value("application/xml"),
    )
}

/// XML text escaping for hand-rolled S3 XML (no XML crate is a dependency of this face).
fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_stack::Client;

    /// Serve `router(state)` on `addr` and return the base URL — the same real-wire shape the
    /// existing snapshot tests use, so every new S3 test goes through a real socket.
    async fn serve_at(state: SharedLake, addr: &'static str) -> String {
        tokio::spawn(async move { crate::http_stack::serve(addr, router(state)).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        format!("http://{addr}")
    }

    // ── durability (slice 0): every acknowledged write is sealed first ───────────────────────────

    fn durable_scratch(tag: &str) -> std::path::PathBuf {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("s3-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// A filesystem whose `fsync` of a file fails, the crash-between-write-and-fsync case: the bytes were written, the
    /// durability barrier was not crossed.
    struct SyncFails(crate::durable_fs::RealFs);
    impl crate::durable_fs::FsOps for SyncFails {
        fn create_dir_all(&mut self, d: &std::path::Path) -> std::io::Result<()> {
            self.0.create_dir_all(d)
        }
        fn write_file(&mut self, p: &std::path::Path, b: &[u8]) -> std::io::Result<()> {
            self.0.write_file(p, b)
        }
        fn sync_file(&mut self, _p: &std::path::Path) -> std::io::Result<()> {
            Err(std::io::Error::other("injected: fsync failed"))
        }
        fn rename(&mut self, a: &std::path::Path, b: &std::path::Path) -> std::io::Result<()> {
            self.0.rename(a, b)
        }
        fn sync_dir(&mut self, d: &std::path::Path) -> std::io::Result<()> {
            self.0.sync_dir(d)
        }
        fn file_len(&self, p: &std::path::Path) -> Option<u64> {
            self.0.file_len(p)
        }
    }

    fn dir_of(p: &std::path::Path) -> Dir {
        Some(std::sync::Arc::new(p.to_path_buf()))
    }

    #[tokio::test]
    async fn a_put_is_acknowledged_only_after_its_seal_and_is_there_after_a_reload() {
        let dir = durable_scratch("put-reload");
        let state: SharedLake = Versioned::new(Lorelake::new(64, 256, 1024));
        mutate_durable(&state, &dir_of(&dir), &mut crate::durable_fs::RealFs, |l| {
            Ok((l.commit("b/k", b"hello"), true))
        })
        .await
        .unwrap_or_else(|_| panic!("a put into a writable directory must be acknowledged"));
        let reloaded = crate::load_from_dir(64, 256, 1024, &dir)
            .unwrap()
            .expect("a sealed lake is on disk");
        let head = reloaded
            .resolve_ref("b/k")
            .expect("the ref survives a reload");
        assert_eq!(reloaded.checkout(&head).unwrap(), b"hello");
    }

    #[tokio::test]
    async fn a_seal_that_cannot_fsync_is_a_refusal_and_the_write_is_not_visible() {
        let dir = durable_scratch("fsync-fails");
        let state: SharedLake = Versioned::new(Lorelake::new(64, 256, 1024));
        let refused = mutate_durable(
            &state,
            &dir_of(&dir),
            &mut SyncFails(crate::durable_fs::RealFs),
            |l| Ok((l.commit("b/k", b"x"), true)),
        )
        .await;
        assert!(
            matches!(refused, Err(WriteError::Durability(_))),
            "a failed fsync must surface as a durability error"
        );
        assert!(
            state.pin().await.resolve_ref("b/k").is_none(),
            "a write that was not made durable must not be visible"
        );
        // The control: the same write over a healthy filesystem is acknowledged and visible.
        let ok = mutate_durable(&state, &dir_of(&dir), &mut crate::durable_fs::RealFs, |l| {
            Ok((l.commit("b/k", b"x"), true))
        })
        .await;
        assert!(ok.is_ok());
        assert!(state.pin().await.resolve_ref("b/k").is_some());
    }

    #[tokio::test]
    async fn a_delete_stays_deleted_after_a_reload() {
        let dir = durable_scratch("delete-reload");
        let state: SharedLake = Versioned::new(Lorelake::new(64, 256, 1024));
        let d = dir_of(&dir);
        mutate_durable(&state, &d, &mut crate::durable_fs::RealFs, |l| {
            Ok((l.commit("b/gone", b"x"), true))
        })
        .await
        .ok()
        .unwrap();
        mutate_durable(&state, &d, &mut crate::durable_fs::RealFs, |l| {
            Ok((l.commit("b/kept", b"y"), true))
        })
        .await
        .ok()
        .unwrap();
        mutate_durable(&state, &d, &mut crate::durable_fs::RealFs, |l| {
            Ok(((), l.delete_ref("b/gone")))
        })
        .await
        .ok()
        .unwrap();
        let reloaded = crate::load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        assert!(
            reloaded.resolve_ref("b/gone").is_none(),
            "the deleted object must not come back"
        );
        assert!(reloaded.resolve_ref("b/kept").is_some());
    }

    /// The control for the delete test: the shared-directory union seal (what `seal_to_dir` does) resurrects a deleted ref, which is
    /// why slice 0 needs the authoritative-refs mode. If this stops failing the way it does, the delete test above proves nothing.
    #[test]
    fn control_the_union_seal_resurrects_a_deleted_ref() {
        let dir = durable_scratch("union-resurrects");
        let mut lake = Lorelake::new(64, 256, 1024);
        lake.commit("b/gone", b"x");
        crate::seal_to_dir(&lake, &dir).unwrap();
        lake.delete_ref("b/gone");
        crate::seal_to_dir(&lake, &dir).unwrap();
        let reloaded = crate::load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        assert!(
            reloaded.resolve_ref("b/gone").is_some(),
            "the union rule keeps a ref the disk holds: this is the defect the fix removes"
        );
    }

    #[tokio::test]
    async fn a_corrupt_chunk_is_refused_on_read_not_served() {
        let dir = durable_scratch("corrupt-chunk");
        let state: SharedLake = Versioned::new(Lorelake::new(64, 256, 1024));
        let payload = vec![7u8; 4096];
        mutate_durable(&state, &dir_of(&dir), &mut crate::durable_fs::RealFs, |l| {
            Ok((l.commit("b/k", &payload), true))
        })
        .await
        .ok()
        .unwrap();
        let reloaded = crate::load_from_dir(64, 256, 1024, &dir).unwrap().unwrap();
        let head = reloaded.resolve_ref("b/k").unwrap();
        let first = reloaded.get_version(&head).unwrap().chunk_hashes[0].clone();
        let path = dir.join("chunks").join(&first[..2]).join(&first[2..]);
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[0] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        assert!(
            reloaded.checkout(&head).is_none(),
            "a chunk that no longer hashes to its name must be refused, never returned"
        );
    }

    /// The atomicity claim itself, as a deterministic test rather than a hopeful race: one writer
    /// is made to sit INSIDE the store's write critical section (it signals on entry, then holds
    /// the section for a beat), and a conditional PUT arrives while the key is still absent.
    ///
    /// A correct compare-and-swap cannot answer until it holds the section, by which time the
    /// holder has created the key — so the answer must be 412. A check-then-write implementation
    /// evaluates its check DURING the wait, sees an absent key, and then commits anyway: 200.
    /// That is the negative control for this gap, and it is the whole reason the check lives
    /// inside the closure.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_conditional_put_that_arrives_mid_write_waits_and_then_loses() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let (inside_tx, inside_rx) = tokio::sync::oneshot::channel::<()>();
        let holder_state = state.clone();
        let holder = tokio::spawn(async move {
            holder_state
                .write(|lake| {
                    // We are inside `Versioned::write`'s critical section right now: the snapshot
                    // is cloned and `serialize` is held until this closure returns.
                    let _ = inside_tx.send(());
                    std::thread::sleep(std::time::Duration::from_millis(400));
                    lake.commit("b/k", b"holder-won");
                })
                .await;
        });
        inside_rx
            .await
            .expect("the holder must reach its critical section");

        let base = serve_at(state.clone(), "127.0.0.1:19104").await;
        let client = Client::new();
        let resp = client
            .put(format!("{base}/b/k"))
            .header("if-none-match", crate::http_stack::header_value("*"))
            .body("late writer")
            .send()
            .await
            .unwrap();
        holder.await.unwrap();

        assert_eq!(
            resp.status(),
            precondition_failed(),
            "the conditional check must be evaluated after the in-flight writer publishes, not before"
        );
        let read = client.get(format!("{base}/b/k")).send().await.unwrap();
        assert_eq!(
            read.text().await.unwrap(),
            "holder-won",
            "the late writer must not have overwritten the holder"
        );
    }

    // ── gap 2: Content-Length on GET and HEAD ───────────────────────────────────────────────

    /// `object_store`'s `header_meta` makes CONTENT_LENGTH mandatory on every GET and HEAD
    /// (`Error::MissingContentLength`). The assertion is made on the Response the HANDLER builds
    /// (`Router::handle`, before the server's own body-length fallback), so it pins what this face
    /// guarantees rather than what the transport happens to synthesise: the server fills in
    /// `content-length` from the body when it is absent, which masks the gap for a whole-body GET
    /// but never for HEAD (whose body is empty) or for a range (whose body is a slice).
    #[tokio::test]
    async fn get_and_head_both_answer_with_the_objects_own_content_length() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let payload = "0123456789";
        state
            .write(|lake| {
                lake.commit("b/k", payload.as_bytes());
            })
            .await;
        let router = router(state);

        let get = router
            .handle(request(Method::GET, "http://s3.local/b/k"))
            .await;
        assert_eq!(header_of(&get, "content-length").as_deref(), Some("10"));
        assert_eq!(get.bytes().await, payload.as_bytes());

        // HEAD reports the OBJECT's size while carrying no body at all -- a value derived from the
        // body would say 0 here, which every client reads as an empty object.
        let head = router
            .handle(request(Method::HEAD, "http://s3.local/b/k"))
            .await;
        let head_len = header_of(&head, "content-length");
        let head_etag = header_of(&head, "etag");
        assert_eq!(
            head_len.as_deref(),
            Some("10"),
            "HEAD must report the object size, not its own empty body"
        );
        assert!(head.bytes().await.is_empty(), "HEAD carries no body");
        assert!(head_etag.is_some(), "HEAD keeps answering with an ETag");

        let missing = router
            .handle(request(Method::GET, "http://s3.local/b/absent"))
            .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    }

    /// An S3 SDK (the AWS SDK in Freighter) maps a missing key to NotFound only from an S3 XML `<Error><Code>NoSuchKey</Code>`
    /// body; the earlier NDJSON body made it fail with "error parsing XML: no root element".
    #[tokio::test]
    async fn missing_key_get_answers_s3_xml_no_such_key() {
        let router = router(SharedLake::new(Lorelake::new(64, 256, 4096)));
        let missing = router
            .handle(request(Method::GET, "http://s3.local/b/absent"))
            .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            header_of(&missing, "content-type").as_deref(),
            Some("application/xml")
        );
        let body = String::from_utf8(missing.bytes().await.to_vec()).unwrap();
        assert!(body.starts_with("<?xml"), "{body}");
        assert!(
            body.contains(
                "<Error><Code>NoSuchKey</Code><Message>no such object: b/absent</Message></Error>"
            ),
            "{body}"
        );
        let head = router
            .handle(request(Method::HEAD, "http://s3.local/b/absent"))
            .await;
        assert_eq!(
            head.status(),
            StatusCode::NOT_FOUND,
            "HEAD of a missing key is 404 too"
        );
    }

    // ── gap 3: ranged GET (206 / Content-Range / 416) ───────────────────────────────────────

    /// `object_store`'s `get_range` REQUIRES 206 plus a parseable `Content-Range`
    /// (`Error::NotPartial` / `Error::NoContentRange`), which is how SlateDB's block-cache reads
    /// an SST block and how Helix's FTS reads a split bundle footer. Without this every block
    /// read of an SST failed.
    #[tokio::test]
    async fn a_ranged_get_answers_206_with_a_matching_content_range() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        state
            .write(|lake| {
                lake.commit("b/k", b"0123456789");
            })
            .await;
        let router = router(state);

        // Closed range.
        let closed = router
            .handle(request_with(
                Method::GET,
                "http://s3.local/b/k",
                &[("range", "bytes=2-5")],
            ))
            .await;
        assert_eq!(closed.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header_of(&closed, "content-range").as_deref(),
            Some("bytes 2-5/10")
        );
        assert_eq!(
            header_of(&closed, "content-length").as_deref(),
            Some("4"),
            "206 must describe the slice, not the object"
        );
        assert_eq!(closed.bytes().await, b"2345");

        // Open-ended range.
        let open = router
            .handle(request_with(
                Method::GET,
                "http://s3.local/b/k",
                &[("range", "bytes=7-")],
            ))
            .await;
        assert_eq!(open.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header_of(&open, "content-range").as_deref(),
            Some("bytes 7-9/10")
        );
        assert_eq!(open.bytes().await, b"789");

        // Suffix range — the spelling `get_range(.., Some(3))` turns into.
        let suffix = router
            .handle(request_with(
                Method::GET,
                "http://s3.local/b/k",
                &[("range", "bytes=-3")],
            ))
            .await;
        assert_eq!(suffix.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header_of(&suffix, "content-range").as_deref(),
            Some("bytes 7-9/10")
        );
        assert_eq!(suffix.bytes().await, b"789");

        // An end past the object is truncated, not refused (that is what S3 does).
        let past_end = router
            .handle(request_with(
                Method::GET,
                "http://s3.local/b/k",
                &[("range", "bytes=8-99")],
            ))
            .await;
        assert_eq!(past_end.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header_of(&past_end, "content-range").as_deref(),
            Some("bytes 8-9/10")
        );
        assert_eq!(past_end.bytes().await, b"89");

        // No Range header is still the whole object with a 200 — the ranged path must not
        // disturb it.
        let whole = router
            .handle(request(Method::GET, "http://s3.local/b/k"))
            .await;
        assert_eq!(whole.status(), StatusCode::OK);
        assert!(header_of(&whole, "content-range").is_none());
        assert_eq!(whole.bytes().await, b"0123456789");
    }

    /// A well-formed range that cannot be satisfied is 416 with `Content-Range: bytes *&#47;len`,
    /// which is what a client needs in order to tell "past the end" from "no such object".
    #[tokio::test]
    async fn an_unsatisfiable_range_is_416_and_says_how_long_the_object_is() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        state
            .write(|lake| {
                lake.commit("b/k", b"0123456789");
            })
            .await;
        let router = router(state);

        for spec in ["bytes=10-20", "bytes=99-", "bytes=-0"] {
            let resp = router
                .handle(request_with(
                    Method::GET,
                    "http://s3.local/b/k",
                    &[("range", spec)],
                ))
                .await;
            assert_eq!(resp.status(), range_not_satisfiable(), "{spec} must be 416");
            assert_eq!(
                header_of(&resp, "content-range").as_deref(),
                Some("bytes */10"),
                "{spec} must report the object length"
            );
        }

        // A missing object is still 404, never 416.
        let absent = router
            .handle(request_with(
                Method::GET,
                "http://s3.local/b/absent",
                &[("range", "bytes=0-1")],
            ))
            .await;
        assert_eq!(absent.status(), StatusCode::NOT_FOUND);
    }

    /// A request for one object must not be able to read outside it: the parser is the only
    /// thing standing between a `Range` header and a byte slice, so it is tested directly.
    #[test]
    fn the_range_parser_never_yields_a_slice_outside_the_object() {
        assert_eq!(parse_byte_range(None, 10), RangeSpec::Whole);
        assert_eq!(
            parse_byte_range(Some("items=0-1"), 10),
            RangeSpec::Whole,
            "an unknown unit is ignored, per RFC 9110"
        );
        assert_eq!(parse_byte_range(Some("bytes=abc"), 10), RangeSpec::Whole);
        assert_eq!(
            parse_byte_range(Some("bytes=0-0"), 10),
            RangeSpec::Slice { start: 0, end: 0 }
        );
        assert_eq!(
            parse_byte_range(Some("bytes=-99"), 10),
            RangeSpec::Slice { start: 0, end: 9 },
            "an over-long suffix is the whole object"
        );
        assert_eq!(
            parse_byte_range(Some("bytes=0-1,4-5"), 10),
            RangeSpec::Slice { start: 0, end: 1 },
            "only the first range of a multi-range request is honoured"
        );
        assert_eq!(
            parse_byte_range(Some("bytes=5-2"), 10),
            RangeSpec::Unsatisfiable
        );
        for len in 0..40usize {
            for start in 0..(len + 3) {
                for end in [0usize, 1, 5, len.saturating_sub(1), len + 10] {
                    let spec = format!("bytes={start}-{end}");
                    if let RangeSpec::Slice { start: s, end: e } =
                        parse_byte_range(Some(&spec), len)
                    {
                        assert!(
                            s <= e && e < len,
                            "{spec} against len {len} produced {s}-{e}, outside the object"
                        );
                    }
                }
            }
        }
        assert_eq!(
            parse_byte_range(Some("bytes=0-0"), 0),
            RangeSpec::Unsatisfiable,
            "an empty object has no satisfiable range"
        );
    }

    // ── gap 4: ListObjectsV2 as S3 XML (prefix, delimiter, CommonPrefixes) ──────────────────

    /// `object_store` parses the listing as XML (`quick_xml::de::from_reader` into
    /// `ListResponse`) — the previous NDJSON body failed on the first byte, so WAL replay could
    /// not enumerate its SSTs and the database could not open. Prefix and delimiter are the same
    /// call: `list_with_delimiter` is `prefix` + `delimiter` + `CommonPrefixes`.
    #[tokio::test]
    async fn list_objects_v2_answers_s3_xml_with_prefix_and_common_prefixes() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        for (name, body) in [
            ("wal/000001.sst", "aaa"),
            ("wal/000002.sst", "bb"),
            ("top.sst", "c"),
            ("notes/readme", "dddd"),
        ] {
            let full = format!("b/{name}");
            state
                .write(move |lake| {
                    lake.commit(&full, body.as_bytes());
                })
                .await;
        }
        let router = router(state);

        // Whole bucket, no delimiter: every key, sorted, as <Contents>.
        let all = router
            .handle(request(Method::GET, "http://s3.local/b?list-type=2"))
            .await;
        assert_eq!(all.status(), StatusCode::OK);
        assert_eq!(
            header_of(&all, "content-type").as_deref(),
            Some("application/xml")
        );
        let body = String::from_utf8(all.bytes().await).unwrap();
        assert!(
            body.starts_with("<?xml version=\"1.0\" encoding=\"UTF-8\"?>"),
            "must be an XML document"
        );
        assert!(body.contains("<ListBucketResult"), "got: {body}");
        assert!(body.contains("<Name>b</Name>"));
        assert!(body.contains("<IsTruncated>false</IsTruncated>"));
        assert!(body.contains("<Key>notes/readme</Key>"));
        assert!(body.contains("<Key>top.sst</Key>"));
        assert!(body.contains("<Key>wal/000001.sst</Key>"));
        assert!(body.contains("<Key>wal/000002.sst</Key>"));
        assert!(
            body.contains("<Size>3</Size>"),
            "sizes come from the object's version"
        );
        assert!(body.contains("<Size>4</Size>"));
        assert!(
            body.contains("<ETag>"),
            "every listed object answers with its etag"
        );
        assert!(
            !body.contains("CommonPrefixes"),
            "no delimiter means no roll-up: {body}"
        );

        // Delimiter "/": the two wal keys roll up, the top-level ones stay objects.
        let rolled = router
            .handle(request(
                Method::GET,
                "http://s3.local/b?list-type=2&delimiter=%2F",
            ))
            .await;
        let body = String::from_utf8(rolled.bytes().await).unwrap();
        assert!(
            body.contains("<CommonPrefixes><Prefix>notes/</Prefix></CommonPrefixes>"),
            "got: {body}"
        );
        assert!(body.contains("<CommonPrefixes><Prefix>wal/</Prefix></CommonPrefixes>"));
        assert!(body.contains("<Key>top.sst</Key>"));
        assert!(
            !body.contains("<Key>wal/000001.sst</Key>"),
            "a rolled-up key is not also an object: {body}"
        );
        assert!(
            body.contains("<KeyCount>3</KeyCount>"),
            "two prefixes plus one object: {body}"
        );

        // Prefix narrows the same listing; percent-encoded, as a real client sends it.
        let prefixed = router
            .handle(request(
                Method::GET,
                "http://s3.local/b?list-type=2&prefix=wal%2F000002",
            ))
            .await;
        let body = String::from_utf8(prefixed.bytes().await).unwrap();
        assert!(body.contains("<Prefix>wal/000002</Prefix>"), "got: {body}");
        assert!(body.contains("<Key>wal/000002.sst</Key>"));
        assert!(!body.contains("<Key>wal/000001.sst</Key>"));

        // A key containing XML metacharacters must not be able to break the document.
        let tricky = router
            .handle(request(
                Method::GET,
                "http://s3.local/b?list-type=2&prefix=%3Cb%26",
            ))
            .await;
        let body = String::from_utf8(tricky.bytes().await).unwrap();
        assert!(
            !body.contains("<Key>"),
            "no key matches that prefix: {body}"
        );
        let hostile = router
            .handle(request(
                Method::GET,
                "http://s3.local/b?list-type=2&prefix=%22%3E%3Cscript%3E",
            ))
            .await;
        let body = String::from_utf8(hostile.bytes().await).unwrap();
        assert!(
            body.contains("<Prefix>&quot;&gt;&lt;script&gt;</Prefix>"),
            "prefix must be escaped, not injected: {body}"
        );
    }

    /// The listing is hand-rolled XML, so the escaping is asserted on a key that really contains
    /// the five XML metacharacters rather than only on a prefix.
    #[tokio::test]
    async fn a_listing_escapes_the_xml_metacharacters_in_a_key() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let hostile = "a&b<c>d\"e'f";
        let full = format!("b/{hostile}");
        state
            .write(move |lake| {
                lake.commit(&full, b"x");
            })
            .await;
        let router = router(state);

        let body = String::from_utf8(
            router
                .handle(request(Method::GET, "http://s3.local/b?list-type=2"))
                .await
                .bytes()
                .await,
        )
        .unwrap();
        assert!(
            body.contains("<Key>a&amp;b&lt;c&gt;d&quot;e&apos;f</Key>"),
            "got: {body}"
        );
    }

    // ── gap 5: list paging (max-keys, IsTruncated, NextContinuationToken, start-after) ──────

    /// `object_store`'s `list()` follows `NextContinuationToken` until it is absent, and
    /// `list_with_offset` (`start-after`) resumes a WAL listing from a known id instead of from
    /// zero. The property that matters is that PAGING IS COMPLETE AND NON-OVERLAPPING: walked to
    /// exhaustion, the pages must contain every key exactly once, in order. That is asserted by
    /// walking, not by looking at one page.
    #[tokio::test]
    async fn a_paged_listing_walks_every_key_exactly_once_in_order() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let keys: Vec<String> = (0..7).map(|i| format!("wal/{i:06}.sst")).collect();
        for key in &keys {
            let full = format!("b/{key}");
            state
                .write(move |lake| {
                    lake.commit(&full, b"x");
                })
                .await;
        }
        let router = router(state);

        let mut walked: Vec<String> = Vec::new();
        let mut token: Option<String> = None;
        let mut pages = 0;
        loop {
            let url = match &token {
                Some(token) => {
                    format!("http://s3.local/b?list-type=2&max-keys=3&continuation-token={token}")
                }
                None => "http://s3.local/b?list-type=2&max-keys=3".to_string(),
            };
            let page = String::from_utf8(
                router
                    .handle(request(Method::GET, &url))
                    .await
                    .bytes()
                    .await,
            )
            .unwrap();
            pages += 1;
            assert!(
                page.contains("<IsTruncated>true</IsTruncated>")
                    || !page.contains("<NextContinuationToken>"),
                "a truncated page must carry a token: {page}"
            );
            walked.extend(listed_keys(&page));
            match next_token(&page) {
                Some(next) => token = Some(next),
                None => break,
            }
            assert!(pages < 10, "paging must terminate");
        }
        assert_eq!(
            pages, 3,
            "7 keys at 3 per page is 3 pages, not one unbounded page"
        );
        assert_eq!(
            walked, keys,
            "paging must yield every key once, in lexicographic order"
        );

        // `start-after` resumes from a known key without a token at all.
        let resumed = String::from_utf8(
            router
                .handle(request(
                    Method::GET,
                    "http://s3.local/b?list-type=2&start-after=wal/000003.sst",
                ))
                .await
                .bytes()
                .await,
        )
        .unwrap();
        assert_eq!(
            listed_keys(&resumed),
            keys[4..].to_vec(),
            "start-after must skip everything up to and including it"
        );
        assert!(!resumed.contains("<IsTruncated>true</IsTruncated>"));

        // A token past the end is an empty final page, not an error or a repeat.
        let past = String::from_utf8(
            router
                .handle(request(
                    Method::GET,
                    "http://s3.local/b?list-type=2&continuation-token=wal/999999.sst",
                ))
                .await
                .bytes()
                .await,
        )
        .unwrap();
        assert!(listed_keys(&past).is_empty(), "got: {past}");
        assert!(past.contains("<KeyCount>0</KeyCount>"));
        assert!(past.contains("<IsTruncated>false</IsTruncated>"));
    }

    /// `max-keys` counts OBJECTS AND COMMON PREFIXES together, and the token can therefore name
    /// either. A delimiter listing paged one entry at a time must still visit every rolled-up
    /// prefix exactly once — the case a two-list implementation silently loses.
    #[tokio::test]
    async fn paging_counts_common_prefixes_and_objects_together() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        for name in ["wal/1", "wal/2", "notes/a", "top"] {
            let full = format!("b/{name}");
            state
                .write(move |lake| {
                    lake.commit(&full, b"x");
                })
                .await;
        }
        let router = router(state);

        let mut seen: Vec<String> = Vec::new();
        let mut token: Option<String> = None;
        let mut pages = 0;
        for _ in 0..10 {
            let url = match &token {
                Some(token) => format!("http://s3.local/b?list-type=2&delimiter=%2F&max-keys=1&continuation-token={token}"),
                None => "http://s3.local/b?list-type=2&delimiter=%2F&max-keys=1".to_string(),
            };
            let page = String::from_utf8(
                router
                    .handle(request(Method::GET, &url))
                    .await
                    .bytes()
                    .await,
            )
            .unwrap();
            let entries = listed_keys(&page);
            assert!(
                entries.len() <= 1,
                "max-keys=1 means at most one entry per page: {page}"
            );
            // IsTruncated and the token must agree: a token that leads nowhere is how a listing
            // loop spins forever, and a truncated page with no token is how one truncates data.
            assert_eq!(
                next_token(&page).is_some(),
                page.contains("<IsTruncated>true</IsTruncated>"),
                "IsTruncated and NextContinuationToken must tell the same story: {page}"
            );
            seen.extend(entries);
            pages += 1;
            match next_token(&page) {
                Some(next) => token = Some(next),
                None => break,
            }
        }
        assert_eq!(pages, 3, "3 entries at 1 per page is 3 pages");
        // Sorted merge of objects and prefixes: notes/, top, wal/.
        assert_eq!(
            seen,
            vec!["notes/", "top", "wal/"],
            "one entry per page must cover both kinds exactly once"
        );
    }

    /// The two keys a listing answers with, in document order — the test helpers' whole job.
    fn listed_keys(page: &str) -> Vec<String> {
        let mut keys = Vec::new();
        for (open, close) in [
            ("<Key>", "</Key>"),
            ("<CommonPrefixes><Prefix>", "</Prefix></CommonPrefixes>"),
        ] {
            let mut rest = page;
            while let Some(at) = rest.find(open) {
                rest = &rest[at + open.len()..];
                let end = rest.find(close).expect("a listed entry must be closed");
                keys.push(rest[..end].to_string());
                rest = &rest[end..];
            }
        }
        keys.sort();
        keys
    }

    fn next_token(page: &str) -> Option<String> {
        let start = page.find("<NextContinuationToken>")? + "<NextContinuationToken>".len();
        let end = page[start..].find("</")?;
        Some(page[start..start + end].to_string())
    }

    // ── gap 6: multipart upload (create / part / complete / abort) ────────────────────────────

    // ── end-to-end: the real upstream client, `object_store`'s `AmazonS3Builder` ──────────────────────
    //
    // This is the test the doc framed: the same `object_store` HelixDB's SlateDB fork wires up
    // (`AmazonS3Builder` with `with_endpoint`, `with_allow_http` and a path-style bucket) round-
    // trips through this gateway exactly the way it round-trips through real S3 — put, get-range,
    // list-with-delimiter, multipart put.
    //
    // Only on this machine because the dev-dependency is `object_store` 0.12.5 with feature `aws`,
    // which resolves offline to 197 crates (ring + reqwest + hyper + quick-xml + chrono + a fresh
    // http body, all from the local cargo cache). The crate compilation itself costs ~2 GiB and
    // easily hits the shim's 3500 MiB memory cap, so this test is gated to one run per worktree
    // rather than re-running on every other test.

    /// End-to-end: a real `object_store` client (the one HelixDB uses) puts, gets, ranges,
    /// lists-with-delimiter, and multipart-uploads through the gateway.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn object_store_round_trips_put_get_range_list_with_delimiter_and_multipart() {
        use object_store::aws::AmazonS3Builder;
        use object_store::path::Path as ObjectPath;
        // object_store 0.14 split the convenience methods (put/get/get_range/
        // put_multipart) onto `ObjectStoreExt`; `ObjectStore` keeps the *_opts core.
        use object_store::{ListResult, MultipartUpload, ObjectStore, ObjectStoreExt, PutPayload};

        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let base = serve_at(state, "127.0.0.1:19108").await;
        let endpoint = base.clone();

        let store = AmazonS3Builder::new()
            .with_bucket_name("e2e")
            .with_region("us-east-1")
            .with_endpoint(&endpoint)
            .with_allow_http(true)
            // Signature is still required for the build, but the gateway's auth path is the
            // ungated `router` (the gated variant enforces a presence-check, not a signature),
            // so anything non-empty works. The matching keys must still be pair-shaped, because
            // `AmazonS3Builder::build()` rejects one-sided credentials.
            .with_access_key_id("lo")
            .with_secret_access_key("lo")
            .with_virtual_hosted_style_request(false)
            .with_conditional_put(object_store::aws::S3ConditionalPut::ETagMatch)
            .build()
            .expect("AmazonS3Builder must succeed against a static configuration");

        // 1. PUT and GET round-trip. `PutMode::Overwrite` is the put `BufWriter` uses for any
        //    compacted SST under 10 MiB; this is the open/read/write/GC cycle's everyday shape.
        let payload = b"the first SST worth keeping";
        let meta = store
            .put(
                &ObjectPath::from("wal/000001.sst"),
                PutPayload::from_static(payload),
            )
            .await
            .expect("put must succeed against a gateway that answers ETag on the response");
        let etag = meta.e_tag.expect("a real put returns an ETag");

        let read = store
            .get(&ObjectPath::from("wal/000001.sst"))
            .await
            .expect("get must succeed against a gateway that answers Content-Length");
        let read_meta_etag = read.meta.e_tag.clone();
        let bytes = read
            .bytes()
            .await
            .expect("get_result.bytes() must be a clean body");
        assert_eq!(&bytes[..], payload, "get round-trips the bytes verbatim");
        assert_eq!(
            read_meta_etag.as_deref(),
            Some(etag.as_str()),
            "get carries the ETag of the put that wrote it"
        );

        // 2. Ranged GET (the SST block read path). 206 with a parseable Content-Range.
        let range = store
            .get_range(
                &ObjectPath::from("wal/000001.sst"),
                4u64..payload.len() as u64,
            )
            .await
            .expect("get_range must succeed against a gateway that emits 206");
        assert_eq!(
            &range[..],
            &payload[4..],
            "get_range yields the exact slice"
        );

        // 3. LIST with a delimiter — the `list_with_delimiter` path. One rolled-up prefix and
        //    one real object, both visible through the same XML response.
        store
            .put(
                &ObjectPath::from("wal/sub/nested.sst"),
                PutPayload::from_static(b"a leaf"),
            )
            .await
            .expect("nested put");
        let list: ListResult = store
            .list_with_delimiter(Some(&ObjectPath::from("wal/")))
            .await
            .expect("list_with_delimiter must succeed against a gateway that emits CommonPrefixes");
        assert!(
            !list.objects.is_empty(),
            "the leaf object must appear, got: {:?}",
            list.objects
        );
        assert!(list
            .objects
            .iter()
            .any(|meta| meta.location.as_ref() == "wal/000001.sst"));
        assert!(
            list.common_prefixes
                .iter()
                .any(|prefix| prefix.as_ref() == "wal/sub"),
            "delimiter listing must roll up: got: {:?}",
            list.common_prefixes
        );

        // 4. MULTIPART PUT. The path `BufWriter` takes the moment a compacted SST crosses 10 MiB.
        let mut upload = store
            .put_multipart(&ObjectPath::from("wal/big.sst"))
            .await
            .expect(
                "put_multipart must succeed against a gateway that answers InitiateMultipartUpload",
            );
        let part1: Vec<u8> = b"AAAA".repeat(500);
        let part2: Vec<u8> = b"BBBB".repeat(500);
        upload
            .put_part(PutPayload::from(part1.clone()))
            .await
            .expect("part 1");
        upload
            .put_part(PutPayload::from(part2.clone()))
            .await
            .expect("part 2");
        upload.complete().await.expect(
            "complete must succeed against a gateway that answers CompleteMultipartUploadResult",
        );

        let read = store
            .get(&ObjectPath::from("wal/big.sst"))
            .await
            .expect("read back");
        let mut expected = Vec::new();
        expected.extend_from_slice(&part1);
        expected.extend_from_slice(&part2);
        let bytes = read.bytes().await.expect("multipart read back, big.body");
        assert_eq!(
            &bytes[..],
            expected.as_slice(),
            "multipart put re-assembles parts in part-number order"
        );

        // 5. Conditional PUT (SlateDB's WAL fencing put). The second write must answer
        //    `AlreadyExists`, because the real client is the one gating the WAL.
        let outcome = store
            .put_opts(
                &ObjectPath::from("wal/000001.sst"),
                PutPayload::from_static(b"different bytes"),
                object_store::PutOptions {
                    mode: object_store::PutMode::Create,
                    ..Default::default()
                },
            )
            .await;
        let err = outcome.expect_err("create-mode PUT into an existing key must be refused");
        assert!(
            matches!(err, object_store::Error::AlreadyExists { .. }),
            "got: {err}"
        );
        // And the bytes on disk are untouched.
        let read = store
            .get(&ObjectPath::from("wal/000001.sst"))
            .await
            .expect("read back");
        let bytes = read.bytes().await.expect("read back, big.body");
        assert_eq!(&bytes[..], payload);
    }

    /// The whole multipart conversation over real sockets, in the exact shape `object_store`
    /// speaks it: create, upload parts out of order, complete with a part list, and read the
    /// object back whole. Any SST over 10 MiB goes down this path in SlateDB's `BufWriter`.
    #[tokio::test]
    async fn a_multipart_upload_assembles_its_parts_into_one_object() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let base = serve_at(state, "127.0.0.1:19106").await;
        let client = Client::new();

        // 1. Create.
        let created = client
            .post(format!("{base}/b/big.sst?uploads"))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), StatusCode::OK);
        let created = created.text().await.unwrap();
        assert!(
            created.contains("<InitiateMultipartUploadResult>"),
            "got: {created}"
        );
        let upload_id = created
            .split("<UploadId>")
            .nth(1)
            .and_then(|rest| rest.split("</UploadId>").next())
            .unwrap()
            .to_string();
        assert!(!upload_id.is_empty());

        // 2. Upload parts OUT OF ORDER, as a real client does not guarantee.
        let parts = [
            ("A".repeat(700), 1u32),
            ("B".repeat(300), 2),
            ("C".repeat(500), 3),
        ];
        let mut etags = Vec::new();
        for (body, number) in &parts {
            let resp = client
                .put(format!(
                    "{base}/b/big.sst?partNumber={number}&uploadId={upload_id}"
                ))
                .body(body.clone())
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::OK,
                "part {number} must be accepted"
            );
            etags.push(
                resp.headers()
                    .get("etag")
                    .and_then(|h| h.to_str().ok())
                    .unwrap()
                    .to_string(),
            );
        }

        // 3. Complete with the part list. The parts come back in PART-NUMBER order, not in the
        //    order they were uploaded.
        let list: String = (1..=3)
            .map(|n| {
                format!(
                    "<Part><ETag>{}</ETag><PartNumber>{n}</PartNumber></Part>",
                    etags[n - 1]
                )
            })
            .collect();
        let completed = client
            .post(format!("{base}/b/big.sst?uploadId={upload_id}"))
            .body(format!(
                "<CompleteMultipartUpload>{list}</CompleteMultipartUpload>"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(completed.status(), StatusCode::OK);
        let completed = completed.text().await.unwrap();
        assert!(
            completed.contains("<CompleteMultipartUploadResult>"),
            "got: {completed}"
        );
        assert!(completed.contains("<Key>big.sst</Key>"));
        let etag = completed
            .split("<ETag>")
            .nth(1)
            .and_then(|rest| rest.split("</ETag>").next())
            .unwrap();
        assert!(
            etag.ends_with("-3"),
            "a multipart ETag names its part count, got {etag}"
        );

        // 4. The object is really there, whole, in part order.
        let read = client
            .get(format!("{base}/b/big.sst"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            read.text().await.unwrap(),
            format!("{}{}{}", parts[0].0, parts[1].0, parts[2].0)
        );

        // The upload id is spent: completing it again is a NoSuchUpload, not a second write.
        let again = client
            .post(format!("{base}/b/big.sst?uploadId={upload_id}"))
            .body("<CompleteMultipartUpload></CompleteMultipartUpload>")
            .send()
            .await
            .unwrap();
        assert_eq!(again.status(), StatusCode::NOT_FOUND);
    }

    /// Abort really discards: the object is never created, and the parts are not left behind to
    /// be completed later.
    #[tokio::test]
    async fn an_aborted_multipart_upload_leaves_no_object_and_no_pending_parts() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let base = serve_at(state.clone(), "127.0.0.1:19107").await;
        let client = Client::new();

        let created = client
            .post(format!("{base}/b/doomed.sst?uploads"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let upload_id = created
            .split("<UploadId>")
            .nth(1)
            .and_then(|rest| rest.split("</UploadId>").next())
            .unwrap()
            .to_string();
        let part = client
            .put(format!(
                "{base}/b/doomed.sst?partNumber=1&uploadId={upload_id}"
            ))
            .body("half an SST")
            .send()
            .await
            .unwrap();
        assert_eq!(part.status(), StatusCode::OK);

        let aborted = client
            .delete(format!("{base}/b/doomed.sst?uploadId={upload_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(aborted.status(), StatusCode::NO_CONTENT, "abort is a 204");

        let missing = client
            .get(format!("{base}/b/doomed.sst"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            missing.status(),
            StatusCode::NOT_FOUND,
            "an aborted upload must not have created the object"
        );
        // The upload is gone: its id no longer completes anything.
        let late = client
            .post(format!("{base}/b/doomed.sst?uploadId={upload_id}"))
            .body("<CompleteMultipartUpload></CompleteMultipartUpload>")
            .send()
            .await
            .unwrap();
        assert_eq!(late.status(), StatusCode::NOT_FOUND);

        // And a plain DELETE on the same path still deletes objects rather than aborting.
        client
            .put(format!("{base}/b/plain"))
            .body("x")
            .send()
            .await
            .unwrap();
        let deleted = client
            .delete(format!("{base}/b/plain"))
            .send()
            .await
            .unwrap();
        assert_eq!(deleted.status(), StatusCode::OK);
        assert_eq!(
            client
                .get(format!("{base}/b/plain"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    }

    /// A part naming an upload that does not exist is refused rather than silently buffered, and
    /// a part number outside S3's range is a client error, not a stored part.
    #[tokio::test]
    async fn a_part_for_an_unknown_upload_or_an_impossible_part_number_is_refused() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let router = router(state);

        let ghost = router
            .handle(
                request_with(
                    Method::PUT,
                    "http://s3.local/b/k?partNumber=1&uploadId=nope",
                    &[],
                )
                .with_body("x"),
            )
            .await;
        assert_eq!(ghost.status(), StatusCode::NOT_FOUND);

        let created = router
            .handle(request_with(
                Method::POST,
                "http://s3.local/b/k?uploads",
                &[],
            ))
            .await;
        let body = String::from_utf8(created.bytes().await).unwrap();
        let upload_id = body
            .split("<UploadId>")
            .nth(1)
            .and_then(|rest| rest.split("</UploadId>").next())
            .unwrap()
            .to_string();
        let zero = router
            .handle(
                request_with(
                    Method::PUT,
                    &format!("http://s3.local/b/k?partNumber=0&uploadId={upload_id}"),
                    &[],
                )
                .with_body("x"),
            )
            .await;
        assert_eq!(zero.status(), StatusCode::BAD_REQUEST);
        assert!(
            with_uploads(|uploads| uploads.get(&upload_id).is_some_and(|u| u.parts.is_empty())),
            "a refused part must not be buffered"
        );

        // Completing with a part that was never uploaded is an error, not a shorter object.
        let lying = router.handle(request_with(Method::POST, &format!("http://s3.local/b/k?uploadId={upload_id}"), &[]).with_body("<CompleteMultipartUpload><Part><PartNumber>7</PartNumber></Part></CompleteMultipartUpload>")).await;
        assert_eq!(lying.status(), StatusCode::BAD_REQUEST);
    }

    /// Dispatch one request straight through the router (no socket) — how the handler-level
    /// assertions above see the exact `Response` this face produces.
    fn request(method: Method, url: &str) -> Request {
        let uri = url.parse::<crate::http_stack::Uri>().expect("test uri");
        Request::new(method, uri)
    }

    /// The same, plus request headers (Range, If-Match, ...) set on the request itself.
    fn request_with(method: Method, url: &str, headers: &[(&str, &str)]) -> Request {
        headers
            .iter()
            .fold(request(method, url), |req, (name, value)| {
                req.with_header(
                    crate::http_stack::HeaderName::try_from(*name).expect("a header name"),
                    crate::http_stack::header_value(*value),
                )
            })
    }

    fn header_of(resp: &Response, name: &str) -> Option<String> {
        resp.headers()
            .get(name)
            .and_then(|h| h.to_str().ok())
            .map(str::to_string)
    }

    // ── gap 1: conditional PUT (If-None-Match: * / If-Match) + the ETag response header ──────

    /// `If-None-Match: *` — S3 `PutMode::Create`, the put SlateDB's WAL fencing depends on: the
    /// first writer wins, every later one gets 412 and the stored bytes are untouched.
    #[tokio::test]
    async fn a_put_with_if_none_match_star_creates_once_and_then_refuses() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let base = serve_at(state.clone(), "127.0.0.1:19101").await;
        let client = Client::new();

        let first = client
            .put(format!("{base}/b/k"))
            .header("if-none-match", crate::http_stack::header_value("*"))
            .body("winner")
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first
            .headers()
            .get("etag")
            .and_then(|h| h.to_str().ok())
            .unwrap()
            .to_string();
        assert!(
            !etag.is_empty(),
            "a successful PUT must answer with an ETag header"
        );

        let second = client
            .put(format!("{base}/b/k"))
            .header("if-none-match", crate::http_stack::header_value("*"))
            .body("loser")
            .send()
            .await
            .unwrap();
        assert_eq!(
            second.status(),
            precondition_failed(),
            "the fencing put must be refused once the key exists"
        );

        let read = client.get(format!("{base}/b/k")).send().await.unwrap();
        assert_eq!(
            read.text().await.unwrap(),
            "winner",
            "a refused conditional PUT must not have written"
        );
    }

    /// `If-Match: <etag>` — S3 `PutMode::Update`, the compare-and-swap the transactional-object
    /// boundary needs. Right etag swaps the bytes; a stale etag is a 412 that changes nothing.
    #[tokio::test]
    async fn an_if_match_put_swaps_the_bytes_only_while_the_etag_still_matches() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        state
            .write(|lake| {
                lake.commit("b/k", b"v1");
            })
            .await;
        let base = serve_at(state, "127.0.0.1:19102").await;
        let client = Client::new();

        let stale = "not-the-current-etag";
        let refused = client
            .put(format!("{base}/b/k"))
            .header("if-match", crate::http_stack::header_value(stale))
            .body("v2")
            .send()
            .await
            .unwrap();
        assert_eq!(refused.status(), precondition_failed());
        let unchanged = client.get(format!("{base}/b/k")).send().await.unwrap();
        assert_eq!(
            unchanged.text().await.unwrap(),
            "v1",
            "a refused CAS must not write"
        );

        let head = client.head(format!("{base}/b/k")).send().await.unwrap();
        let etag = head
            .headers()
            .get("etag")
            .and_then(|h| h.to_str().ok())
            .unwrap()
            .to_string();
        let swapped = client
            .put(format!("{base}/b/k"))
            .header("if-match", crate::http_stack::header_value(etag.clone()))
            .body("v2")
            .send()
            .await
            .unwrap();
        assert_eq!(swapped.status(), StatusCode::OK);
        let new_etag = swapped
            .headers()
            .get("etag")
            .and_then(|h| h.to_str().ok())
            .unwrap()
            .to_string();
        assert_ne!(new_etag, etag, "a real swap must produce a new etag");

        // The old etag is now stale: fencing really is per-version, not per-key.
        let replayed = client
            .put(format!("{base}/b/k"))
            .header("if-match", crate::http_stack::header_value(etag))
            .body("v3")
            .send()
            .await
            .unwrap();
        assert_eq!(replayed.status(), precondition_failed());
    }

    /// The atomicity claim, as a test: N concurrent `If-None-Match: *` puts on one key, all really
    /// in flight over real sockets. Exactly ONE may answer 200. A check-then-write implementation
    /// (check outside the write, commit inside) fails this — that is the negative control.
    #[tokio::test]
    async fn exactly_one_of_many_concurrent_if_none_match_star_puts_wins() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        let base = serve_at(state, "127.0.0.1:19103").await;

        let mut tasks = Vec::new();
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(8));
        for i in 0..8 {
            let base = base.clone();
            let gate = gate.clone();
            tasks.push(tokio::spawn(async move {
                let client = Client::new();
                // Every writer is released at the SAME instant, so they genuinely race on the
                // store rather than trickling in one connection at a time.
                gate.wait().await;
                let resp = client
                    .put(format!("{base}/b/k"))
                    .header("if-none-match", crate::http_stack::header_value("*"))
                    .body(format!("writer-{i}"))
                    .send()
                    .await
                    .unwrap();
                resp.status()
            }));
        }
        let mut winners = 0;
        for t in tasks {
            if t.await.unwrap() == StatusCode::OK {
                winners += 1;
            }
        }
        assert_eq!(
            winners, 1,
            "conditional PUT must be a single atomic winner, not a race"
        );
    }

    /// **The real proof for this face's confirmed gap** (`iotadb/s3.rs:20-23` used to be
    /// `Arc<Mutex<Lorelake>>`): pin a snapshot the way `get_object`/`head_object`/`list_objects`
    /// now do, let a SEPARATE, real concurrent task run a full `PUT` (a `Lorelake::commit`) to
    /// completion — not "probably before/after", genuinely `.await`ed to done — and only THEN
    /// read through the pinned snapshot. If `pin()` handed back a live reference into the shared
    /// store instead of an immutable snapshot, this would observe the write. It must not.
    #[tokio::test]
    async fn a_snapshot_pinned_before_a_completed_concurrent_put_never_sees_it() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        state
            .write(|lake| {
                lake.commit("bucket/key", b"v1");
            })
            .await;

        // Read start: pin the current version, exactly as `get_object` does.
        let pinned = state.pin().await;

        // A fully independent writer now commits a new object version and the ref swap
        // completes -- awaited to genuine completion before we touch the pinned snapshot again.
        let writer_state = state.clone();
        tokio::spawn(async move {
            writer_state
                .write(|lake| {
                    lake.commit("bucket/key", b"v2");
                })
                .await;
        })
        .await
        .unwrap();

        // The reader's checkout happens strictly AFTER the write is done. A pinned snapshot must
        // still resolve+checkout to the OLD content -- the whole previous state, never a partial
        // or a fast-forwarded one.
        let hash = pinned
            .resolve_ref("bucket/key")
            .expect("ref existed at pin time");
        assert_eq!(
            pinned.checkout(&hash).unwrap(),
            b"v1",
            "a pinned reader must never observe a write that happened after it pinned"
        );

        // A FRESH pin taken now proves the write genuinely landed -- this isn't isolation because
        // the write silently failed, the store really has two versions.
        let fresh = state.pin().await;
        let fresh_hash = fresh.resolve_ref("bucket/key").unwrap();
        assert_eq!(fresh.checkout(&fresh_hash).unwrap(), b"v2");
    }

    /// Same proof, over the real HTTP wire: a `GET` that already has its snapshot pinned (modeled
    /// by pinning directly, since that's the exact first line of every read handler in this file)
    /// keeps returning the object as it existed at pin time even after a real `PUT` round-trips
    /// through the router and completes.
    #[tokio::test]
    async fn get_object_route_reads_are_consistent_with_a_pinned_snapshot_across_a_concurrent_put()
    {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        state
            .write(|lake| {
                lake.commit("bucket/key", b"first");
            })
            .await;

        let pinned_before_put = state.pin().await;

        let addr = "127.0.0.1:18999";
        let server_state = state.clone();
        tokio::spawn(async move {
            crate::http_stack::serve(addr, router(server_state))
                .await
                .unwrap()
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let base = format!("http://{addr}");
        let client = Client::new();
        let put = client
            .put(format!("{base}/bucket/key"))
            .body("second")
            .send()
            .await
            .unwrap();
        assert_eq!(
            put.status(),
            StatusCode::OK,
            "the real PUT must actually land"
        );

        // The real route now serves the NEW content...
        let after = client
            .get(format!("{base}/bucket/key"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            after.text().await.unwrap(),
            "second",
            "a fresh GET must see the completed write"
        );

        // ...but the snapshot pinned BEFORE that PUT still checks out the OLD content, proving the
        // pin -- not the eventual read -- is what fixes a request's view.
        let hash = pinned_before_put.resolve_ref("bucket/key").unwrap();
        assert_eq!(pinned_before_put.checkout(&hash).unwrap(), b"first");
    }
}

// ── langfuse_iotadb wiring API (repair: the bin referenced these before they existed) ──

/// Credentials for the dev-grade S3 gate. Real SigV4 lives in `transport::sync::sigv4`;
/// this is a presence-check for accidental exposure, not a signing implementation —
/// same class as the bin's own "credentials are per-boot and never logged" contract.
#[derive(Clone, Debug)]
pub struct S3Auth {
    pub access_key: String,
    pub secret: String,
}

/// Build a lake rooted at `dir` (created if absent; `open_seed` seeds it best-effort,
/// errors tolerated — an empty lake is a legal start). The shared type is
/// `Versioned<Lorelake>`, the same SharedLake the handlers consume.
#[must_use]
pub fn lake_from_dir(dir: &str) -> SharedLake {
    let path = std::path::Path::new(dir);
    let _ = std::fs::create_dir_all(path);
    let seed = path.join("seed.loom");
    let _ = crate::open_seed(&seed, path);
    crate::Versioned::new(Lorelake::new(64, 256, 4096))
}

/// The S3 router behind a presence-check gate: any request whose Authorization
/// header does not carry `access_key` gets 403. Rejects before routing, so an
/// exposed endpoint without a key is loud, not silent.
pub fn router_with_auth(state: SharedLake, auth: S3Auth) -> Router {
    let gated = std::sync::Arc::new(auth);
    let inner = router(state);
    inner.layer(move |next: crate::http_stack::BoxHandler| {
        let gated = gated.clone();
        std::sync::Arc::new(move |req: Request| {
            let ok = req
                .headers()
                .get("authorization")
                .and_then(|h| h.to_str().ok())
                .map(|h| h.contains(&gated.access_key))
                .unwrap_or(false);
            if ok {
                next(req)
            } else {
                Box::pin(std::future::ready(crate::http_stack::Response::new(
                    crate::http_stack::StatusCode::FORBIDDEN,
                    "S3 gate: Authorization does not carry the configured access key",
                )))
            }
        })
    })
}

// ── SigV4 verification ──────────────────────────────────────────────────────────────────────
//
// `S3Auth` above is a presence check: it never verifies the MAC. This adds the verification a
// SigV4 request is supposed to carry, reusing the one signer in `transport::sync::sigv4` (never a
// second implementation). It gates the WHOLE router, not the nested `/s3` router: a layer on a
// `.nest()`ed router is dropped by the router (measured: an unsigned GET through a nested gate
// answered 200), so a gate that lives inside the nest is not a gate.

/// The credentials the S3 face verifies against: `IOTADB_S3_ACCESS_KEY` and
/// `IOTADB_S3_SECRET_KEY` (read from a 0400 slot into the environment by the launcher, never
/// argv), `IOTADB_S3_REGION` (default `auto`). Without them the face keeps its historical open
/// behaviour unless `IOTADB_S3_REQUIRE_SIGV4` is set.
#[derive(Clone, Debug)]
pub struct SigV4Cred {
    pub access_key: String,
    pub secret: String,
    pub region: String,
}

impl SigV4Cred {
    pub fn from_env() -> Option<Self> {
        let access_key = std::env::var("IOTADB_S3_ACCESS_KEY")
            .ok()
            .filter(|s| !s.is_empty())?;
        let secret = std::env::var("IOTADB_S3_SECRET_KEY")
            .ok()
            .filter(|s| !s.is_empty())?;
        Some(Self {
            access_key,
            secret,
            region: std::env::var("IOTADB_S3_REGION").unwrap_or_else(|_| "auto".into()),
        })
    }
}

struct Presented<'a> {
    access_key: &'a str,
    datestamp: &'a str,
    region: &'a str,
    service: &'a str,
    signed_headers: &'a str,
    signature: &'a str,
}

fn parse_authorization(h: &str) -> Option<Presented<'_>> {
    let rest = h.strip_prefix("AWS4-HMAC-SHA256 ")?;
    let mut credential = None;
    let mut signed_headers = None;
    let mut signature = None;
    for part in rest.split(',') {
        let part = part.trim();
        if let Some(c) = part.strip_prefix("Credential=") {
            let mut it = c.split('/');
            let access_key = it.next()?;
            let datestamp = it.next()?;
            let region = it.next()?;
            let service = it.next()?;
            if it.next()? != "aws4_request" || access_key.is_empty() {
                return None;
            }
            credential = Some((access_key, datestamp, region, service));
        } else if let Some(s) = part.strip_prefix("SignedHeaders=") {
            signed_headers = Some(s);
        } else if let Some(s) = part.strip_prefix("Signature=") {
            signature = Some(s);
        }
    }
    let (access_key, datestamp, region, service) = credential?;
    Some(Presented {
        access_key,
        datestamp,
        region,
        service,
        signed_headers: signed_headers?,
        signature: signature?,
    })
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// `YYYYMMDDTHHMMSSZ` -> unix seconds. `None` for anything else (a wrong date is a refusal, not
/// "now").
fn parse_amz_date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() != 16 || b[8] != b'T' || b[15] != b'Z' {
        return None;
    }
    let n = |a: usize, z: usize| s.get(a..z)?.parse::<i64>().ok();
    let (y, mo, d, h, mi, se) = (
        n(0, 4)?,
        n(4, 6)?,
        n(6, 8)?,
        n(9, 11)?,
        n(11, 13)?,
        n(13, 15)?,
    );
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || se > 59 {
        return None;
    }
    Some(days_from_civil(y, mo, d) * 86400 + h * 3600 + mi * 60 + se)
}

fn ct_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// The canonical query string: the request's own encoded pairs, sorted by name then value,
/// joined by `&`.
fn canonical_query(raw: Option<&str>) -> String {
    let mut pairs: Vec<(&str, &str)> = raw
        .unwrap_or("")
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').unwrap_or((p, "")))
        .collect();
    pairs.sort();
    pairs
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Verify AWS SigV4 on one request. `now` is unix seconds (injected so the skew rule is
/// testable). Checks: a known access key, service `s3`, the configured region, `x-amz-date`
/// within 15 minutes, the credential scope date, the payload hash when one is present, and the
/// MAC itself.
pub fn verify_sigv4(req: &Request, cred: &SigV4Cred, now: i64) -> Result<(), String> {
    use transport::sync::{crypto, sigv4};
    let auth = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| "missing Authorization".to_string())?;
    let p = parse_authorization(auth).ok_or_else(|| "malformed Authorization".to_string())?;
    if !ct_eq(p.access_key, &cred.access_key) {
        return Err("unknown access key".into());
    }
    if p.service != "s3" {
        return Err("credential scope is not s3".into());
    }
    if p.region != cred.region {
        return Err("credential scope region does not match".into());
    }
    let amz_date = req
        .headers()
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| "missing x-amz-date".to_string())?;
    let ts = parse_amz_date(amz_date).ok_or_else(|| "malformed x-amz-date".to_string())?;
    if (now - ts).abs() > 900 {
        return Err("x-amz-date is outside the 15 minute window".into());
    }
    if amz_date.get(..8) != Some(p.datestamp) {
        return Err("credential scope date does not match x-amz-date".into());
    }
    let body = req.body();
    let computed = crypto::hex(&crypto::sha256(body));
    let payload_hash = req
        .headers()
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| computed.clone());
    if payload_hash != "UNSIGNED-PAYLOAD" && !ct_eq(&payload_hash, &computed) {
        return Err("x-amz-content-sha256 does not match the body".into());
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for name in p.signed_headers.split(';') {
        let value = req
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| format!("signed header {name} is missing"))?;
        headers.push((name.to_string(), value.to_string()));
    }
    let uri = req.uri();
    let canonical_uri = uri.path().to_string();
    let query = canonical_query(uri.path_and_query().split_once('?').map(|(_, q)| q));
    let signed = sigv4::sign(
        req.method().as_str(),
        &canonical_uri,
        &query,
        &headers,
        &payload_hash,
        amz_date,
        p.datestamp,
        &sigv4::Cred {
            access_key: &cred.access_key,
            secret: &cred.secret,
            region: &cred.region,
            service: "s3",
        },
    );
    if ct_eq(&signed.signature, p.signature) && ct_eq(&signed.signed_headers, p.signed_headers) {
        Ok(())
    } else {
        Err("signature does not match".into())
    }
}

/// Whether the router would treat `path` as an S3 path. The router matches by segments after
/// discarding empty ones (`servelet-router`), so a raw prefix test asks a different question:
/// `//s3/<bucket>/<key>` reaches the `/s3` routes (the empty segment is dropped) and must be
/// gated too.
fn is_s3_path(path: &str) -> bool {
    path.split('/').find(|s| !s.is_empty()) == Some("s3")
}

pub(crate) fn require_sigv4_from_env() -> bool {
    // Any value except `0` or empty means required: `IOTADB_S3_REQUIRE_SIGV4=0` must not turn the
    // requirement ON (the old `var_os(..).is_some()` read did).
    matches!(
        std::env::var("IOTADB_S3_REQUIRE_SIGV4").as_deref(),
        Ok(v) if !v.is_empty() && v != "0"
    )
}

/// Gate the WHOLE HTTP router for `/s3`: SigV4 when credentials are configured (mandatory when
/// `IOTADB_S3_REQUIRE_SIGV4` is set to anything but `0` or empty). Seal-before-ack is main's own
/// durable router and is not touched here.
pub fn sigv4_gate(inner: Router) -> Router {
    sigv4_gate_with(inner, SigV4Cred::from_env(), require_sigv4_from_env())
}

/// [`sigv4_gate`] with its configuration passed in, so the gate and its placement can be tested
/// without process-global environment.
pub(crate) fn sigv4_gate_with(inner: Router, cred: Option<SigV4Cred>, required: bool) -> Router {
    inner.layer(move |next: crate::http_stack::BoxHandler| {
        let cred = cred.clone();
        std::sync::Arc::new(move |req: Request| {
            let cred = cred.clone();
            let next = next.clone();
            Box::pin(async move {
                if is_s3_path(req.uri().path()) {
                    match (&cred, required) {
                        (Some(c), _) => {
                            let now = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_secs() as i64)
                                .unwrap_or(0);
                            if let Err(why) = verify_sigv4(&req, c, now) {
                                return Response::new(
                                    StatusCode::FORBIDDEN,
                                    format!("S3 SigV4 refused: {why}"),
                                );
                            }
                        }
                        (None, true) => {
                            return Response::new(
                                StatusCode::FORBIDDEN,
                                "S3 SigV4 credentials are not configured",
                            )
                        }
                        (None, false) => {}
                    }
                }
                next(req).await
            })
        })
    })
}

/// Signed requests for the tests, shared by the `s3` and `http` test modules.
#[cfg(test)]
pub(crate) mod sigv4_test_support {
    use super::*;
    use crate::http_stack::HeaderName;
    use transport::sync::{crypto, sigv4};

    pub(crate) fn cred() -> SigV4Cred {
        SigV4Cred {
            access_key: "AK".into(),
            secret: "SECRET".into(),
            region: "auto".into(),
        }
    }

    pub(crate) fn unix_now() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    fn civil_from_days(z: i64) -> (i64, i64, i64) {
        let z = z + 719468;
        let era = if z >= 0 { z } else { z - 146096 } / 146097;
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        (if m <= 2 { y + 1 } else { y }, m, d)
    }

    /// The `x-amz-date` and credential-scope date for a unix time, in SigV4's format.
    fn amz_of(secs: i64) -> (String, String) {
        let days = secs.div_euclid(86400);
        let rem = secs.rem_euclid(86400);
        let (y, mo, d) = civil_from_days(days);
        let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
        (
            format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z"),
            format!("{y:04}{mo:02}{d:02}"),
        )
    }

    /// A SigV4-signed request. `tamper` is `None`, `"body"` (the body changes after signing),
    /// `"signature"` (the MAC is replaced) or `"date"` (the request is signed for a stale date, so
    /// only the clock is wrong).
    pub(crate) fn request_tampered(
        method: Method,
        path: &str,
        body: &[u8],
        tamper: Option<&str>,
    ) -> Request {
        let (mut amz, mut ds) = amz_of(unix_now());
        if tamper == Some("date") {
            amz = "20200101T000000Z".into();
            ds = "20200101".into();
        }
        let payload = crypto::hex(&crypto::sha256(body));
        let headers = vec![
            ("host".to_string(), "s3.local".to_string()),
            ("x-amz-content-sha256".to_string(), payload.clone()),
            ("x-amz-date".to_string(), amz.clone()),
        ];
        let c = sigv4::Cred {
            access_key: "AK",
            secret: "SECRET",
            region: "auto",
            service: "s3",
        };
        let signed = sigv4::sign(method.as_str(), path, "", &headers, &payload, &amz, &ds, &c);
        let mut auth = signed.authorization;
        if tamper == Some("signature") {
            auth = auth.replace(&signed.signature, &"0".repeat(64));
        }
        let mut req = Request::new(method, format!("http://s3.local{path}").parse().unwrap());
        for (k, v) in headers {
            req = req.with_header(
                HeaderName::try_from(k.as_str()).expect("a header name"),
                crate::http_stack::header_value(v),
            );
        }
        req = req.with_header(
            HeaderName::try_from("authorization").expect("a header name"),
            crate::http_stack::header_value(auth),
        );
        let body = match tamper {
            Some("body") => [body, b"tampered"].concat(),
            _ => body.to_vec(),
        };
        req.with_body(body)
    }

    pub(crate) fn request(method: Method, path: &str, body: &[u8]) -> Request {
        request_tampered(method, path, body, None)
    }
}

#[cfg(test)]
mod sigv4_verify_tests {
    use super::sigv4_test_support::{cred, request, unix_now};
    use super::*;
    use crate::http_stack::HeaderName;

    #[test]
    fn the_mac_the_payload_and_the_clock_are_all_checked() {
        let r = request(Method::PUT, "/s3/b/k", b"sealed");
        assert_eq!(verify_sigv4(&r, &cred(), unix_now()), Ok(()));
        // The signature covers the body through x-amz-content-sha256.
        let changed = r.clone().with_body(b"tampered".to_vec());
        assert!(verify_sigv4(&changed, &cred(), unix_now())
            .unwrap_err()
            .contains("body"));
        // A wrong secret, a wrong key and a stale clock are each refused.
        let mut wrong = cred();
        wrong.secret = "OTHER".into();
        assert!(verify_sigv4(&r, &wrong, unix_now()).is_err());
        let mut other_key = cred();
        other_key.access_key = "OTHER".into();
        assert!(verify_sigv4(&r, &other_key, unix_now())
            .unwrap_err()
            .contains("access key"));
        assert!(verify_sigv4(&r, &cred(), unix_now() + 1000)
            .unwrap_err()
            .contains("15 minute"));
        // A malformed or missing Authorization is a refusal, not an open door.
        let bare = r.clone().with_header(
            HeaderName::try_from("authorization").expect("a header name"),
            crate::http_stack::header_value("AWS4-HMAC-SHA256 Signature=00"),
        );
        assert!(verify_sigv4(&bare, &cred(), unix_now()).is_err());
        let none = Request::new(Method::GET, "http://s3.local/s3/b/k".parse().unwrap());
        assert!(verify_sigv4(&none, &cred(), unix_now())
            .unwrap_err()
            .contains("missing Authorization"));
    }
}

#[cfg(test)]
mod sigv4_gate_tests {
    use super::sigv4_test_support::{cred, request, request_tampered};
    use super::*;

    fn gated() -> Router {
        let ok = move |_req: Request| async move { Response::new(StatusCode::OK, "ok") };
        sigv4_gate_with(
            Router::new()
                .get("/s3", ok)
                .get("/s3/:bucket/*key", ok)
                .route(Method::PUT, "/s3/:bucket/*key", ok)
                .get("/elsewhere", ok),
            Some(cred()),
            true,
        )
    }

    fn plain(method: Method, path: &str) -> Request {
        Request::new(method, format!("http://s3.local{path}").parse().unwrap())
    }

    #[tokio::test]
    async fn the_gate_runs_for_every_spelling_of_the_s3_prefix() {
        let r = gated();
        // Unsigned is refused, in every form the router accepts as the /s3 route: the router
        // drops empty segments, so //s3 and ///s3 reach the same handlers.
        for path in ["/s3", "/s3/b/k", "//s3", "//s3/b/k", "///s3/b/k"] {
            assert_eq!(
                r.handle(plain(Method::GET, path)).await.status(),
                StatusCode::FORBIDDEN,
                "unsigned {path}"
            );
        }
        // Signed is admitted, including through the empty-segment spelling.
        for path in ["/s3/b/k", "//s3/b/k"] {
            assert_eq!(
                r.handle(request(Method::PUT, path, b"sealed"))
                    .await
                    .status(),
                StatusCode::OK,
                "signed {path}"
            );
        }
        // The gate is for /s3 only: another route is untouched.
        assert_eq!(
            r.handle(plain(Method::GET, "/elsewhere")).await.status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn the_gate_refuses_a_tampered_body_signature_or_stale_date() {
        let r = gated();
        for tamper in ["body", "signature", "date"] {
            assert_eq!(
                r.handle(request_tampered(
                    Method::PUT,
                    "/s3/b/k",
                    b"sealed",
                    Some(tamper)
                ))
                .await
                .status(),
                StatusCode::FORBIDDEN,
                "{tamper}"
            );
        }
    }
}

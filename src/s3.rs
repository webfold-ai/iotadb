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
//! ([`crate::sangdb::Versioned`]): every read handler calls [`Versioned::pin`] once at the top —
//! an `Arc` clone, O(1) — and reads through that pinned `Lorelake` snapshot via its real
//! `resolve_ref`/`checkout`/`get_version`/`list_refs` API for the rest of the request, with no
//! lock held at all. Every write handler calls [`Versioned::write`], which clones the current
//! snapshot, applies `Lorelake::commit`/`delete_ref` to the PRIVATE clone, and publishes it —
//! exactly the pointer-swap-as-transaction model: a reader pinned before a write completes keeps
//! seeing the whole previous state, never a partial one, regardless of what writers do afterward.

use crate::sangdb::Lorelake;
use crate::sangdb::Versioned;
use bedrock::{Method, PathParams, Request, Response, Router, StatusCode};

/// A Lorelake instance, shared across all S3 request handlers — the one object store, made safe
/// for concurrent readers that never block on a writer (see the module doc).
pub type SharedLake = Versioned<Lorelake>;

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
        body.push_str(&format!("{{\"bucket\":{}}}\n", crate::sangdb::http::json_escape(b)));
    }
    ndjson(StatusCode::OK, body)
}

/// `PUT /s3/:bucket` — ensure a bucket exists by committing an empty marker.
async fn create_bucket(state: SharedLake, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing bucket name\"}\n".to_string());
    };
    state
        .write(|lake| {
            // If bucket doesn't exist, commit an empty marker so list_refs picks it up
            if lake.resolve_ref(&bucket).is_none() {
                lake.commit(&bucket, b"");
            }
        })
        .await;
    ndjson(StatusCode::OK, format!("{{\"bucket\":{}}}\n", crate::sangdb::http::json_escape(&bucket)))
}

/// `GET /s3/:bucket` — list objects whose ref name starts with `bucket/`.
async fn list_objects(state: SharedLake, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing bucket name\"}\n".to_string());
    };
    let prefix = format!("{bucket}/");
    let lake = state.pin().await;
    let keys: Vec<String> = lake
        .list_refs()
        .into_iter()
        .filter(|name| name.starts_with(&prefix))
        .map(|name| name[prefix.len()..].to_string())
        .collect();
    let mut body = String::new();
    for k in &keys {
        body.push_str(&format!("{{\"key\":{}}}\n", crate::sangdb::http::json_escape(k)));
    }
    ndjson(StatusCode::OK, body)
}

/// `GET /s3/:bucket/:key` — get an object's full body.
async fn get_object(state: SharedLake, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing bucket\"}\n".to_string());
    };
    let Some(key) = key_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing key\"}\n".to_string());
    };
    let ref_name = format!("{bucket}/{key}");
    // Pin ONE snapshot and resolve+checkout both against it: the version `resolve_ref` names is
    // guaranteed to still `checkout` successfully from this same snapshot even if a writer moves
    // the ref again the instant after we pin — lorelake never mutates or deletes an existing
    // chunk/manifest, it only adds new ones and swaps the pointer.
    let lake = state.pin().await;
    match lake.resolve_ref(&ref_name) {
        Some(hash) => match lake.checkout(&hash) {
            Some(bytes) => Response::new(StatusCode::OK, bytes).with_header("content-type", "application/octet-stream"),
            None => ndjson(StatusCode::INTERNAL_SERVER_ERROR, "{\"error\":\"checkout failed\"}\n".to_string()),
        },
        None => ndjson(StatusCode::NOT_FOUND, format!("{{\"error\":\"no such object: {}\"}}\n", crate::sangdb::http::json_escape(&ref_name))),
    }
}

/// `HEAD /s3/:bucket/:key` — get object metadata (content-length, etag).
async fn head_object(state: SharedLake, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing bucket\"}\n".to_string());
    };
    let Some(key) = key_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing key\"}\n".to_string());
    };
    let ref_name = format!("{bucket}/{key}");
    let lake = state.pin().await;
    match lake.resolve_ref(&ref_name) {
        Some(hash) => {
            let version = lake.get_version(&hash);
            let size = version.map(|v| v.total_bytes).unwrap_or(0);
            Response::new(StatusCode::OK, Vec::new())
                .with_header("content-type", "application/octet-stream")
                .with_header("content-length", size.to_string())
                .with_header("etag", hash)
        }
        None => ndjson(StatusCode::NOT_FOUND, format!("{{\"error\":\"no such object: {}\"}}\n", crate::sangdb::http::json_escape(&ref_name))),
    }
}

/// `PUT /s3/:bucket/:key` — store an object (the request body is the object data).
async fn put_object(state: SharedLake, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing bucket\"}\n".to_string());
    };
    let Some(key) = key_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing key\"}\n".to_string());
    };
    let ref_name = format!("{bucket}/{key}");
    let data = req.body().to_vec();
    let hash = state.write(|lake| lake.commit(&ref_name, &data)).await;
    ndjson(StatusCode::OK, format!("{{\"etag\":{}}}\n", crate::sangdb::http::json_escape(&hash)))
}

/// `DELETE /s3/:bucket/:key` — delete an object (remove the ref; chunks remain content-addressed).
async fn delete_object(state: SharedLake, req: Request) -> Response {
    let Some(bucket) = bucket_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing bucket\"}\n".to_string());
    };
    let Some(key) = key_param(&req) else {
        return ndjson(StatusCode::BAD_REQUEST, "{\"error\":\"missing key\"}\n".to_string());
    };
    let ref_name = format!("{bucket}/{key}");
    state.write(|lake| { lake.delete_ref(&ref_name); }).await;
    ndjson(StatusCode::OK, "{\"deleted\":true}\n".to_string())
}

/// S3-compatible object store router — nestable under any prefix (e.g. `/s3/`).
pub fn router(state: SharedLake) -> Router {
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
        .route(Method::PUT, "/:bucket", bind!(create_bucket))
        .get("/:bucket", bind!(list_objects))
        // Nested keys: S3 keys are full paths — `*key` captures the remaining segments.
        .get("/:bucket/*key", bind!(get_object))
        .route(Method::HEAD, "/:bucket/*key", bind!(head_object))
        .route(Method::PUT, "/:bucket/*key", bind!(put_object))
        .route(Method::DELETE, "/:bucket/*key", bind!(delete_object))
}

// ── helpers (inlined from http.rs to keep s3.rs self-contained) ─────────────────────────────────


fn ndjson(status: StatusCode, body: String) -> Response {
    Response::new(status, body).with_header("content-type", "application/x-ndjson")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Client;

    /// **The real proof for this face's confirmed gap** (`sangdb/s3.rs:20-23` used to be
    /// `Arc<Mutex<Lorelake>>`): pin a snapshot the way `get_object`/`head_object`/`list_objects`
    /// now do, let a SEPARATE, real concurrent task run a full `PUT` (a `Lorelake::commit`) to
    /// completion — not "probably before/after", genuinely `.await`ed to done — and only THEN
    /// read through the pinned snapshot. If `pin()` handed back a live reference into the shared
    /// store instead of an immutable snapshot, this would observe the write. It must not.
    #[tokio::test]
    async fn a_snapshot_pinned_before_a_completed_concurrent_put_never_sees_it() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        state.write(|lake| { lake.commit("bucket/key", b"v1"); }).await;

        // Read start: pin the current version, exactly as `get_object` does.
        let pinned = state.pin().await;

        // A fully independent writer now commits a new object version and the ref swap
        // completes -- awaited to genuine completion before we touch the pinned snapshot again.
        let writer_state = state.clone();
        tokio::spawn(async move {
            writer_state.write(|lake| { lake.commit("bucket/key", b"v2"); }).await;
        })
        .await
        .unwrap();

        // The reader's checkout happens strictly AFTER the write is done. A pinned snapshot must
        // still resolve+checkout to the OLD content -- the whole previous state, never a partial
        // or a fast-forwarded one.
        let hash = pinned.resolve_ref("bucket/key").expect("ref existed at pin time");
        assert_eq!(pinned.checkout(&hash).unwrap(), b"v1", "a pinned reader must never observe a write that happened after it pinned");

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
    async fn get_object_route_reads_are_consistent_with_a_pinned_snapshot_across_a_concurrent_put() {
        let state = SharedLake::new(Lorelake::new(64, 256, 4096));
        state.write(|lake| { lake.commit("bucket/key", b"first"); }).await;

        let pinned_before_put = state.pin().await;

        let addr = "127.0.0.1:18999";
        let server_state = state.clone();
        tokio::spawn(async move { bedrock::serve(addr, router(server_state)).await.unwrap() });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let base = format!("http://{addr}");
        let client = Client::new();
        let put = client.put(format!("{base}/bucket/key")).body("second").send().await.unwrap();
        assert_eq!(put.status(), StatusCode::OK, "the real PUT must actually land");

        // The real route now serves the NEW content...
        let after = client.get(format!("{base}/bucket/key")).send().await.unwrap();
        assert_eq!(after.text().await.unwrap(), "second", "a fresh GET must see the completed write");

        // ...but the snapshot pinned BEFORE that PUT still checks out the OLD content, proving the
        // pin -- not the eventual read -- is what fixes a request's view.
        let hash = pinned_before_put.resolve_ref("bucket/key").unwrap();
        assert_eq!(pinned_before_put.checkout(&hash).unwrap(), b"first");
    }
}

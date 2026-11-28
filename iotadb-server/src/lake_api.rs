//! `lake_api`: Read-only multi-segment `LXS3` shard search route and Lorelake lake wiring.
//!
//! Exposes:
//! - `GET  /lake/:collection/search?q=<query>&limit=<k>`
//! - `POST /lake/:collection/search` with JSON `{ "query": "<query>", "limit": <k> }`
//! - `GET  /lake/search?q=<query>&limit=<k>`
//! - `POST /lake/search` with JSON `{ "query": "<query>", "limit": <k> }`
//!
//! Serves BM25 queries across sharded `LXS3` segments loaded from local Lorelake or cold-started
//! lazily via `iotadb::s3_loop::cold_start` / `query_serve`, returning ranked hits with canonical URL,
//! title, clean excerpt, BM25 score, and WARC provenance — with **zero** full-corpus rebuilds on
//! restart or ref updates.

use std::sync::Arc;

use iotadb::corpus_ingest::search_sharded_lake;
use iotadb::http_stack::{Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::s3_loop::Client as S3Client;
use iotadb::{Lorelake, Versioned};

#[derive(serde::Deserialize)]
struct SearchRequestBody {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    k: Option<usize>,
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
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

fn json_response(status: StatusCode, body: &impl serde::Serialize) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::new(status, bytes).with_header("content-type", "application/json")
}

async fn handle_search(
    lake: Versioned<Lorelake>,
    s3_client: Option<Arc<S3Client>>,
    req: Request,
) -> Response {
    let collection = req
        .extensions()
        .get::<PathParams>()
        .and_then(|p| p.get("collection").map(str::to_string))
        .unwrap_or_else(|| "crawl_shard".to_string());

    let (query_str, limit) = if req.method() == Method::POST && !req.body().is_empty() {
        if let Ok(body) = serde_json::from_slice::<SearchRequestBody>(req.body()) {
            let q = body.query.or(body.q).unwrap_or_default();
            let lim = body.limit.or(body.k).unwrap_or(10);
            (q, lim)
        } else {
            (String::new(), 10)
        }
    } else {
        let pairs = query_pairs(&req);
        let q = pairs
            .iter()
            .find(|(k, _)| k == "q" || k == "query")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let lim = pairs
            .iter()
            .find(|(k, _)| k == "limit" || k == "k")
            .and_then(|(_, v)| v.parse::<usize>().ok())
            .unwrap_or(10);
        (q, lim)
    };

    if query_str.trim().is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": "missing query parameter 'q' or 'query'" }),
        );
    }

    let lake_guard = lake.pin().await;
    match search_sharded_lake(
        &lake_guard,
        &collection,
        &query_str,
        limit,
        s3_client.as_deref(),
    ) {
        Ok(results) => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "collection": collection,
                "query": query_str,
                "total": results.len(),
                "results": results
            }),
        ),
        Err(e) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &serde_json::json!({ "error": e.to_string() }),
        ),
    }
}

/// Create router for `/lake/*` search routes.
pub fn lake_search_router(lake: Versioned<Lorelake>, s3_client: Option<Arc<S3Client>>) -> Router {
    let l1 = lake.clone();
    let c1 = s3_client.clone();
    let l2 = lake.clone();
    let c2 = s3_client.clone();
    let l3 = lake.clone();
    let c3 = s3_client.clone();
    let l4 = lake;
    let c4 = s3_client;

    Router::new()
        .get("/lake/:collection/search", move |req| {
            let l = l1.clone();
            let c = c1.clone();
            async move { handle_search(l, c, req).await }
        })
        .route(Method::POST, "/lake/:collection/search", move |req| {
            let l = l2.clone();
            let c = c2.clone();
            async move { handle_search(l, c, req).await }
        })
        .get("/lake/search", move |req| {
            let l = l3.clone();
            let c = c3.clone();
            async move { handle_search(l, c, req).await }
        })
        .route(Method::POST, "/lake/search", move |req| {
            let l = l4.clone();
            let c = c4.clone();
            async move { handle_search(l, c, req).await }
        })
}

//! `/geo/*` — GeoJSON ingest and Matryoshka-ordered nearest-neighbour search over
//! `iotadb::geo_embed`.
//!
//! - `POST /geo/:table/ingest` — body: a GeoJSON `Feature`, `FeatureCollection` or bare geometry.
//!   The first non-empty batch fits the table's fixed basis; later batches are embedded against it.
//! - `POST /geo/:table/nearest?k=10&coarse=32&rerank=4` — body: a GeoJSON feature, or
//!   `{"lon":..,"lat":..,"text":".."}`. Coarse prefix scan over `coarse` dims, then full-dimension
//!   rerank of the top `k * rerank` candidates.
//! - `POST /geo/:table/refit` — refit the basis over everything stored and re-embed.
//! - `GET  /geo/:table` — count, dimension and cumulative variance at prefix lengths 8/16/32/64.
//!
//! The basis is fixed between refits, so embeddings from before a refit are not comparable with
//! embeddings after one. `refit` re-embeds the whole table, so it is a batch operation.

use iotadb::geo_embed::{GeoError, GeoIndex};
use iotadb::http_stack::{Method, PathParams, Request, Response, Router, StatusCode};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Basis cap for newly created tables. The effective dimension is the smaller of this and the raw
/// feature width (`iotadb::geo_embed::RAW_DIM`).
const MAX_DIM: usize = 128;

#[derive(Clone, Default)]
pub struct GeoState {
    tables: Arc<Mutex<HashMap<String, GeoIndex>>>,
}

fn json_response(status: StatusCode, body: &impl Serialize) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::new(status, bytes).with_header(
        "content-type",
        iotadb::http_stack::header_value("application/json"),
    )
}

fn error_response(status: StatusCode, msg: impl ToString) -> Response {
    json_response(status, &serde_json::json!({ "error": msg.to_string() }))
}

fn table_param(req: &Request) -> Option<String> {
    req.extensions()
        .get::<PathParams>()
        .and_then(|p| p.get("table").map(str::to_string))
}

fn query_param(req: &Request, name: &str) -> Option<String> {
    let query = req.uri().path_and_query().split_once('?').map(|(_, q)| q)?;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        (k == name).then(|| v.to_string())
    })
}

#[allow(clippy::result_large_err)] // the handler's failure IS the HTTP Response it returns
fn usize_param(req: &Request, name: &str, default: usize) -> Result<usize, Response> {
    match query_param(req, name) {
        None => Ok(default),
        Some(v) => v.parse::<usize>().ok().filter(|n| *n > 0).ok_or_else(|| {
            error_response(
                StatusCode::BAD_REQUEST,
                format!("{name} must be a positive integer"),
            )
        }),
    }
}

fn geo_error(e: GeoError) -> Response {
    error_response(StatusCode::BAD_REQUEST, e)
}

fn missing_table() -> Response {
    error_response(StatusCode::BAD_REQUEST, "missing table name")
}

/// `POST /geo/:table/ingest`
async fn ingest(state: GeoState, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table();
    };
    let body = String::from_utf8_lossy(req.body()).into_owned();
    let mut tables = state.tables.lock().await;
    let idx = tables
        .entry(name.clone())
        .or_insert_with(|| GeoIndex::new(MAX_DIM));
    match idx.ingest(&body) {
        Ok(added) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "table": name, "added": added, "total": idx.len(), "dim": idx.dim() }),
        ),
        Err(e) => geo_error(e),
    }
}

/// `POST /geo/:table/nearest?k=&coarse=&rerank=`
async fn nearest(state: GeoState, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table();
    };
    let k = match usize_param(&req, "k", 10) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let coarse = match usize_param(&req, "coarse", 32) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let rerank = match usize_param(&req, "rerank", 4) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let body = String::from_utf8_lossy(req.body()).into_owned();
    let tables = state.tables.lock().await;
    let Some(idx) = tables.get(&name) else {
        return error_response(StatusCode::NOT_FOUND, format!("no such table: {name}"));
    };
    let query = match idx.embed_query(&body) {
        Ok(q) => q,
        Err(e) => return geo_error(e),
    };
    let hits: Vec<serde_json::Value> = idx
        .nearest(&query, k, coarse, rerank)
        .into_iter()
        .map(|h| serde_json::json!({ "id": h.id, "score": h.score }))
        .collect();
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "table": name, "hits": hits }),
    )
}

/// `POST /geo/:table/refit`
async fn refit(state: GeoState, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table();
    };
    let mut tables = state.tables.lock().await;
    let Some(idx) = tables.get_mut(&name) else {
        return error_response(StatusCode::NOT_FOUND, format!("no such table: {name}"));
    };
    idx.refit();
    json_response(StatusCode::OK, &stats_body(&name, idx))
}

/// `GET /geo/:table`
async fn stats(state: GeoState, req: Request) -> Response {
    let Some(name) = table_param(&req) else {
        return missing_table();
    };
    let tables = state.tables.lock().await;
    let Some(idx) = tables.get(&name) else {
        return error_response(StatusCode::NOT_FOUND, format!("no such table: {name}"));
    };
    json_response(StatusCode::OK, &stats_body(&name, idx))
}

fn stats_body(name: &str, idx: &GeoIndex) -> serde_json::Value {
    let energy: serde_json::Map<String, serde_json::Value> = match idx.encoder() {
        Some(enc) => [8usize, 16, 32, 64]
            .iter()
            .filter(|&&k| k <= enc.energy().len())
            .map(|&k| (k.to_string(), serde_json::json!(enc.energy()[k - 1])))
            .collect(),
        None => serde_json::Map::new(),
    };
    serde_json::json!({ "table": name, "count": idx.len(), "dim": idx.dim(), "energy": energy })
}

pub fn geo_router(state: GeoState) -> Router {
    let s1 = state.clone();
    let s2 = state.clone();
    let s3 = state.clone();
    let s4 = state;
    Router::new()
        .route(Method::POST, "/geo/:table/ingest", move |req| {
            let s = s1.clone();
            async move { ingest(s, req).await }
        })
        .route(Method::POST, "/geo/:table/nearest", move |req| {
            let s = s2.clone();
            async move { nearest(s, req).await }
        })
        .route(Method::POST, "/geo/:table/refit", move |req| {
            let s = s3.clone();
            async move { refit(s, req).await }
        })
        .route(Method::GET, "/geo/:table", move |req| {
            let s = s4.clone();
            async move { stats(s, req).await }
        })
}

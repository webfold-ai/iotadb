//! `/memory/v1/*`: the memory tools as thin adapters over `iotadb::memory::service::MemoryService`.
//!
//! One route per tool, `POST /memory/v1/<tool>` with the tool's JSON arguments as the body, the tool's JSON result
//! as the reply (`{"error": ...}` with 400 for a refusal). Plus `POST /memory/v1/import` (a JSON array of event lines,
//! the migration path) and `GET /memory/v1/digest` (counts and content digests for a migration receipt).
//!
//! Authentication is applied to the final router by `main`, like every other face. The state is the service's
//! `iotadb-log` journal in `<IOTADB_DATA_DIR>/memory`; no session process holds a copy of it.

use iotadb::http_stack::{Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::memory::journal::parse_event_json;
use iotadb::memory::service::MemoryService;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

pub type SharedMemory = Arc<Mutex<MemoryService>>;

fn json_response(status: StatusCode, v: &Value) -> Response {
    Response::new(status, serde_json::to_vec(v).unwrap_or_default()).with_header("content-type", "application/json")
}

async fn run<F>(state: SharedMemory, f: F) -> Response
where
    F: FnOnce(&mut MemoryService) -> Result<Value, String> + Send + 'static,
{
    let out = tokio::task::spawn_blocking(move || {
        let mut svc = state.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut svc)
    })
    .await;
    match out {
        Ok(Ok(v)) => json_response(StatusCode::OK, &v),
        Ok(Err(e)) => json_response(StatusCode::BAD_REQUEST, &json!({"error": e})),
        Err(_) => json_response(StatusCode::INTERNAL_SERVER_ERROR, &json!({"error": "memory task failed"})),
    }
}

/// The router; merge it into the server's router before authentication is applied.
pub fn router(state: SharedMemory) -> Router {
    let (s_tool, s_import, s_digest) = (state.clone(), state.clone(), state);
    Router::new()
        .route(Method::POST, "/memory/v1/import", move |req: Request| {
            let state = s_import.clone();
            async move {
                let Ok(lines) = serde_json::from_slice::<Vec<String>>(req.body()) else {
                    return json_response(StatusCode::BAD_REQUEST, &json!({"error": "body must be a JSON array of event lines"}));
                };
                let mut events = Vec::with_capacity(lines.len());
                for l in &lines {
                    match parse_event_json(l) {
                        Ok(e) => events.push(e),
                        Err(e) => return json_response(StatusCode::BAD_REQUEST, &json!({"error": format!("bad event line: {e}")})),
                    }
                }
                run(state, move |svc| svc.import_events(events).map(|a| json!({"imported": a.len(), "allocated": a}))).await
            }
        })
        .route(Method::GET, "/memory/v1/digest", move |_req: Request| {
            let state = s_digest.clone();
            async move { run(state, |svc| Ok(svc.digest())).await }
        })
        .route(Method::POST, "/memory/v1/:tool", move |req: Request| {
            let state = s_tool.clone();
            async move {
                let tool = req
                    .extensions()
                    .get::<PathParams>()
                    .and_then(|p| p.get("tool").map(str::to_string))
                    .unwrap_or_default();
                let args: Value = if req.body().is_empty() {
                    json!({})
                } else {
                    match serde_json::from_slice(req.body()) {
                        Ok(v) => v,
                        Err(e) => return json_response(StatusCode::BAD_REQUEST, &json!({"error": format!("invalid JSON body: {e}")})),
                    }
                };
                run(state, move |svc| svc.call(&tool, &args)).await
            }
        })
}

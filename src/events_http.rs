//! The event log face's HTTP surface (see `event_log.rs` for what the log guarantees).
//!
//! - `POST /<table>/events/append` — NDJSON `{"stream":"s","id":"event-id","data":"..."}` lines (`data` optional, an
//!   opaque UTF-8 string; clients that carry JSON put it in the string). The request is all or nothing. The answer is
//!   one NDJSON line per input, in order: `{"rev":N,"duplicate":false}`; a `(stream, id)` already in the log answers
//!   with its original rev and `"duplicate":true` and writes nothing, so a retry after a timeout is safe. The header
//!   `x-head-rev` is the log's highest rev after the call. Durable on disk before the `200`.
//! - `GET /<table>/events?since=N&stream=S&limit=L&wait_ms=W` — the events with `rev > since` (default 0), in rev order,
//!   at most `limit` (default 1000, max 10000), one NDJSON line each: `{"rev","ts","stream","id","data"}`. With
//!   `wait_ms` (max 30000) and nothing new yet it polls the log every 25 ms and answers as soon as an event arrives or
//!   the wait ends (a long poll; a streaming SSE layer sits on top of this in the callers). `x-head-rev` is the head.
//! - `GET /<table>/events/head` — `{"head":N}`.
//!
//! Without a `IOTADB_DATA_DIR` the face answers `503`: an event log that forgets on restart is not offered.

use std::time::{Duration, Instant};

use super::{
    bad_request, json_str, missing_table_name, ndjson, query_param, table_param, Request, Response,
    StatusCode,
};
use crate::event_log::{EventStore, NewEvent, MAX_BATCH};

pub type SharedEvents = std::sync::Arc<std::sync::Mutex<EventStore>>;

const DEFAULT_LIMIT: usize = 1000;
const MAX_LIMIT: usize = 10_000;
const MAX_WAIT_MS: u64 = 30_000;
const POLL_EVERY: Duration = Duration::from_millis(25);

#[allow(clippy::result_large_err)] // the handler's failure IS the HTTP Response it returns
fn lock(state: &SharedEvents) -> Result<std::sync::MutexGuard<'_, EventStore>, Response> {
    state.lock().map_err(|_| {
        ndjson(
            StatusCode::INTERNAL_SERVER_ERROR,
            "{\"error\":\"the event log is poisoned by an earlier panic\"}\n".to_string(),
        )
    })
}

fn failed(e: &std::io::Error) -> Response {
    use std::io::ErrorKind::{InvalidInput, Unsupported};
    let status = match e.kind() {
        Unsupported => StatusCode::SERVICE_UNAVAILABLE,
        InvalidInput => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    ndjson(
        status,
        format!("{{\"error\":{}}}\n", json_str(&e.to_string())),
    )
}

fn parse_event(line: &str) -> Result<NewEvent, String> {
    let fields = super::object_fields(line)?;
    for (k, _) in &fields {
        if !matches!(k.as_str(), "stream" | "id" | "data") {
            return Err(format!("unknown field {k:?} (expected stream, id, data)"));
        }
    }
    let stream = super::field_string(&fields, "stream")?.ok_or("missing stream")?;
    let id = super::field_string(&fields, "id")?.ok_or("missing id")?;
    let data = super::field_string(&fields, "data")?.unwrap_or_default();
    Ok(NewEvent {
        stream,
        id,
        data: data.into_bytes(),
    })
}

pub(super) async fn append(state: SharedEvents, req: Request) -> Response {
    let Some(table) = table_param(&req) else {
        return missing_table_name();
    };
    let Ok(body) = std::str::from_utf8(req.body()) else {
        return bad_request("the body is not valid UTF-8");
    };
    let mut events = Vec::new();
    for (n, line) in body
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
    {
        match parse_event(line) {
            Ok(e) => events.push(e),
            Err(e) => return bad_request(&format!("line {}: {e}", n + 1)),
        }
    }
    if events.is_empty() {
        return bad_request("the body holds no events");
    }
    if events.len() > MAX_BATCH {
        return bad_request(&format!("at most {MAX_BATCH} events per request"));
    }
    let mut store = match lock(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match store.append(&table, events) {
        Ok((out, head)) => {
            let mut text = String::new();
            for a in out {
                text.push_str(&format!(
                    "{{\"rev\":{},\"duplicate\":{}}}\n",
                    a.rev, a.duplicate
                ));
            }
            ndjson(StatusCode::OK, text).with_header(
                "x-head-rev",
                crate::http_stack::header_value(head.to_string()),
            )
        }
        Err(e) => failed(&e),
    }
}

pub(super) async fn read(state: SharedEvents, req: Request) -> Response {
    let Some(table) = table_param(&req) else {
        return missing_table_name();
    };
    let since = match query_param(&req, "since") {
        None => 0,
        Some(s) => match s.parse::<u64>() {
            Ok(n) => n,
            Err(_) => return bad_request("since must be a non-negative integer"),
        },
    };
    let limit = match query_param(&req, "limit") {
        None => DEFAULT_LIMIT,
        Some(s) => match s.parse::<usize>() {
            Ok(n) if n >= 1 => n.min(MAX_LIMIT),
            _ => return bad_request("limit must be a positive integer"),
        },
    };
    let wait = match query_param(&req, "wait_ms") {
        None => 0,
        Some(s) => match s.parse::<u64>() {
            Ok(n) => n.min(MAX_WAIT_MS),
            Err(_) => return bad_request("wait_ms must be a non-negative integer"),
        },
    };
    let stream = query_param(&req, "stream").filter(|s| !s.is_empty());
    let deadline = Instant::now() + Duration::from_millis(wait);
    loop {
        let (events, head) = {
            let store = match lock(&state) {
                Ok(s) => s,
                Err(r) => return r,
            };
            match store.read(&table, since, stream.as_deref(), limit) {
                Ok(r) => r,
                Err(e) => return failed(&e),
            }
        };
        if !events.is_empty() || Instant::now() >= deadline {
            let mut text = String::new();
            for e in events {
                text.push_str(&format!(
                    "{{\"rev\":{},\"ts\":{},\"stream\":{},\"id\":{},\"data\":{}}}\n",
                    e.rev,
                    e.ts_ms,
                    json_str(&e.stream),
                    json_str(&e.id),
                    json_str(&String::from_utf8_lossy(&e.data))
                ));
            }
            return ndjson(StatusCode::OK, text).with_header(
                "x-head-rev",
                crate::http_stack::header_value(head.to_string()),
            );
        }
        tokio::time::sleep(POLL_EVERY).await;
    }
}

pub(super) async fn head(state: SharedEvents, req: Request) -> Response {
    let Some(table) = table_param(&req) else {
        return missing_table_name();
    };
    let store = match lock(&state) {
        Ok(s) => s,
        Err(r) => return r,
    };
    match store.head(&table) {
        Ok(h) => ndjson(StatusCode::OK, format!("{{\"head\":{h}}}\n")),
        Err(e) => failed(&e),
    }
}

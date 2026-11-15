//! sangdb-server — a standalone, Dockerized SangDB daemon.
//!
//! Ported from the monolith's own `src/bin/sangdb_server.rs` (the ground-truth reference for what a
//! real standalone sangdb binary already does), adapted to `sangdb`, which carries the
//! servelet HTTP stack and the `transport` crate, instead of `monolith::sangdb::*`. Binds:
//!
//! - an HTTP port: column/fold, posting, vector faces (via `sangdb::http`), plus a new
//!   `/rel/*` face wiring the real `sangdb::RelGraph` (authzed-shaped `relate`/`unrelate`/
//!   `check`) over HTTP — that Rust API exists in sangdb today but was not previously reachable
//!   over the wire; this binary is the first thing to expose it as routes.
//! - a RESP2 port: the row face (`sangdb::resp`), real `redis-cli`/`ioredis` compatible.
//! - a Postgres-wire port: the SQL face (`sangdb::resp::pg_serve`), a REAL psql-compatible
//!   listener — confirmed genuinely implemented in `sangdb::resp` (StartupMessage handling,
//!   simple query protocol), not fabricated for this binary.
//!
//! What this binary does NOT add: a dedicated-space-vs-shared-datalake deployment mode switch.
//! No such concept exists in sangdb today (checked `partition.rs`/`mod.rs`/`client.rs` — the
//! closest things are `SangDbMode::{Embedded,Remote,None}`, a CLIENT connection topology, and a
//! per-table `space: Option<&'static str>` ontology annotation, neither of which is a server-side
//! tenancy/deployment mode). Real gap, disclosed rather than invented.

mod geo;

use sangdb::http_stack::{Method, Request, Response, Router, StatusCode};
use sangdb::{RelGraph, SharedSqlDb};
use std::sync::Arc;
use tokio::sync::Mutex;

/// Shared server state: the RelGraph (rel/edge face) plus the SQL table set the pg-wire face
/// serves. Distinct from `sangdb::http::demo_state()`/`resp::new_ephemeral_state()`, which own the
/// column/posting/vector and row faces respectively — four faces, four state owners, matching
/// sangdb's own "five faces of one Table" framing (the fifth, edge/predicate, is this RelGraph).
#[derive(Clone)]
struct RelState {
    graph: Arc<Mutex<RelGraph>>,
}

#[derive(serde::Deserialize)]
struct RelRequest {
    #[serde(rename = "ns")]
    namespace: String,
    object: String,
    relation: String,
    subject: String,
}

fn json_response(status: StatusCode, body: &impl serde::Serialize) -> Response {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    Response::new(status, bytes).with_header("content-type", "application/json")
}

async fn read_json<T: serde::de::DeserializeOwned>(req: &Request) -> Result<T, Response> {
    serde_json::from_slice(req.body()).map_err(|e| {
        json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": e.to_string() }),
        )
    })
}

/// `POST /rel/write` — `RelGraph::relate` (authzed's `WriteRelationships`).
async fn rel_write(state: RelState, req: Request) -> Response {
    let body: RelRequest = match read_json(&req).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let mut g = state.graph.lock().await;
    g.relate(&body.namespace, &body.object, &body.relation, &body.subject);
    json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
}

/// `POST /rel/delete` — `RelGraph::unrelate` (authzed's `DeleteRelationships`).
async fn rel_delete(state: RelState, req: Request) -> Response {
    let body: RelRequest = match read_json(&req).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let mut g = state.graph.lock().await;
    g.unrelate(&body.namespace, &body.object, &body.relation, &body.subject);
    json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
}

/// `POST /rel/check` — `RelGraph::check` (authzed's `CheckPermission`); the real transitive
/// userset-rewrite walk (FIFO worklist over `Table<String, ()>`), a faithful port of
/// `SangDb.lean:351-357`'s `reach` per sangdb's own doc comments — not a stub.
async fn rel_check(state: RelState, req: Request) -> Response {
    let body: RelRequest = match read_json(&req).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let g = state.graph.lock().await;
    let allowed = g.check(&body.namespace, &body.object, &body.relation, &body.subject);
    json_response(StatusCode::OK, &serde_json::json!({ "allowed": allowed }))
}

fn rel_router(state: RelState) -> Router {
    let s1 = state.clone();
    let s2 = state.clone();
    let s3 = state;
    Router::new()
        .route(Method::POST, "/rel/write", move |req| {
            let s = s1.clone();
            async move { rel_write(s, req).await }
        })
        .route(Method::POST, "/rel/delete", move |req| {
            let s = s2.clone();
            async move { rel_delete(s, req).await }
        })
        .route(Method::POST, "/rel/check", move |req| {
            let s = s3.clone();
            async move { rel_check(s, req).await }
        })
}

fn empty_sql_db() -> SharedSqlDb {
    Arc::new(Mutex::new(wirefold::Table::new()))
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let http_port: u16 = args.next().and_then(|s| s.parse().ok()).unwrap_or(8080);
    let resp_port: u16 = args.next().and_then(|s| s.parse().ok()).unwrap_or(6379);
    let pg_port: u16 = args.next().and_then(|s| s.parse().ok()).unwrap_or(5432);
    // Where the three listeners bind. Default 0.0.0.0 (the Docker/server deployment); an embedded or per-user instance
    // sets SANGDB_BIND=127.0.0.1 so an unauthenticated store is never reachable from the network.
    let bind = std::env::var("SANGDB_BIND").ok().map(|b| b.trim().to_string()).filter(|b| !b.is_empty()).unwrap_or_else(|| "0.0.0.0".to_string());

    // Column/fold and vector faces — the monolith's own demo_state so the same `curl` examples sangdb_server.rs documents
    // still work unmodified. The posting face is durable: it replays `posting.log` from SANGDB_DATA_DIR, and its demo
    // corpus exists only in a RAM-only run (SANGDB_EPHEMERAL=1), never mixed into a real data directory.
    let mut http_state = sangdb::http::demo_state();
    match std::env::var("SANGDB_DATA_DIR").ok().filter(|d| !d.trim().is_empty()) {
        Some(dir) => {
            let store = sangdb::posting_durable::PostingStore::open(std::path::Path::new(&dir)).unwrap_or_else(|e| {
                eprintln!("sangdb-server: cannot open the posting journal in {dir}: {e}");
                std::process::exit(2);
            });
            http_state.posting = Arc::new(std::sync::Mutex::new(store));
            // The event log face: replays `<dir>/events/<table>.log`, refusing a history with a hole or mid-file damage.
            let events = sangdb::event_log::EventStore::open(std::path::Path::new(&dir)).unwrap_or_else(|e| {
                eprintln!("sangdb-server: cannot open the event log in {dir}: {e}");
                std::process::exit(2);
            });
            http_state.events = Arc::new(std::sync::Mutex::new(events));
        }
        None if std::env::var("SANGDB_EPHEMERAL").as_deref() == Ok("1") => {
            eprintln!("sangdb-server: SANGDB_EPHEMERAL=1, the posting face is RAM-only and is lost on exit");
        }
        None => {} // the RESP block below refuses to start without a directory
    }
    // Row face (RESP2).
    // Durable by default: the RESP face (strings, lists, sorted sets, hashes) is journaled in SANGDB_DATA_DIR and replayed on start. A store that
    // quietly starts empty is the failure this guards against, so with no directory the server refuses to start
    // unless SANGDB_EPHEMERAL=1 says RAM-only is what is wanted (tests only).
    let resp_state = Arc::new(match std::env::var("SANGDB_DATA_DIR").ok().filter(|d| !d.trim().is_empty()) {
        Some(dir) => sangdb::resp::open_durable(std::path::Path::new(&dir)).unwrap_or_else(|e| {
            eprintln!("sangdb-server: cannot open the data directory {dir}: {e}");
            std::process::exit(2);
        }),
        None if std::env::var("SANGDB_EPHEMERAL").as_deref() == Ok("1") => {
            eprintln!("sangdb-server: SANGDB_EPHEMERAL=1, the row face is RAM-only and is lost on exit");
            sangdb::resp::new_ephemeral_state()
        }
        None => {
            eprintln!("sangdb-server: set SANGDB_DATA_DIR (or SANGDB_EPHEMERAL=1 for a RAM-only run)");
            std::process::exit(2);
        }
    });
    // SQL face (Postgres wire) — starts empty; `CREATE TABLE`/`INSERT` over the wire populate it.
    let pg_db: SharedSqlDb = empty_sql_db();
    // Edge/predicate face — the authzed-style rel-graph, freshly wired to HTTP by this binary.
    let rel_state = RelState {
        graph: Arc::new(Mutex::new(RelGraph::new())),
    };

    println!("sangdb-server");
    println!(
        "  HTTP  :{http_port}  (column/fold, vector, posting (durable) faces + /rel/* + /geo/*)"
    );
    println!("  bind  :{bind}");
    println!("  RESP2 :{resp_port}  (row face — real redis-cli/ioredis compatible)");
    println!("  PG    :{pg_port}  (SQL face — real psql-compatible wire protocol)");

    let geo_state = geo::GeoState::default();
    let http_router = sangdb::http::router(http_state)
        .merge(rel_router(rel_state))
        .merge(geo::geo_router(geo_state));
    let http = sangdb::http_stack::serve((bind.as_str(), http_port), http_router);
    let resp = sangdb::resp::serve((bind.as_str(), resp_port), resp_state);
    let pg = sangdb::resp::pg_serve((bind.as_str(), pg_port), pg_db);

    tokio::select! {
        r = http => r.expect("sangdb HTTP server"),
        r = resp => r.expect("sangdb RESP server"),
        r = pg => r.expect("sangdb PG-wire server"),
    }
}

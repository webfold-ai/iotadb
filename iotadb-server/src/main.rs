//! iotadb-server — a standalone, Dockerized IotaDB daemon.
//!
//! Ported from the monolith's own `src/bin/iotadb_server.rs` (the ground-truth reference for what a
//! real standalone iotadb binary already does), adapted to `iotadb`, which carries the
//! servelet HTTP stack and the `transport` crate, instead of `monolith::iotadb::*`. Binds:
//!
//! - an HTTP port: column/fold, posting, vector faces (via `iotadb::http`), plus a new
//!   `/rel/*` face wiring the real `iotadb::rel_store::DurableRel` (authzed-shaped `relate`/`unrelate`/
//!   `check`) over HTTP — that Rust API exists in iotadb today but was not previously reachable
//!   over the wire; this binary is the first thing to expose it as routes.
//! - a RESP2 port: the row face (`iotadb::resp`), real `redis-cli`/`ioredis` compatible.
//! - a Postgres-wire port: the SQL face (`iotadb::resp::pg_serve`), a REAL psql-compatible
//!   listener — confirmed genuinely implemented in `iotadb::resp` (StartupMessage handling,
//!   simple query protocol), not fabricated for this binary.
//!
//! What this binary does NOT add: a dedicated-space-vs-shared-datalake deployment mode switch.
//! No such concept exists in iotadb today (checked `partition.rs`/`mod.rs`/`client.rs` — the
//! closest things are `IotadbMode::{Embedded,Remote,None}`, a CLIENT connection topology, and a
//! per-table `space: Option<&'static str>` ontology annotation, neither of which is a server-side
//! tenancy/deployment mode). Real gap, disclosed rather than invented.

use iotadb_server::{face_auth, geo, plan_api, tls};

use iotadb::http_stack::{Method, Request, Response, Router, StatusCode};
use iotadb::rel_store::DurableRel;
use iotadb::SharedSqlDb;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Shared server state: the DurableRel (rel/edge face) plus the SQL table set the pg-wire face
/// serves. Distinct from `iotadb::http::demo_state()`/`resp::new_ephemeral_state()`, which own the
/// column/posting/vector and row faces respectively — four faces, four state owners, matching
/// iotadb's own "five faces of one Table" framing (the fifth, edge/predicate, is this DurableRel).
#[derive(Clone)]
struct RelState {
    graph: Arc<Mutex<DurableRel>>,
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
    Response::new(status, bytes).with_header(
        "content-type",
        iotadb::http_stack::header_value("application/json"),
    )
}

#[allow(clippy::result_large_err)] // the failure IS the HTTP Response it returns
async fn read_json<T: serde::de::DeserializeOwned>(req: &Request) -> Result<T, Response> {
    serde_json::from_slice(req.body()).map_err(|e| {
        json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": e.to_string() }),
        )
    })
}

/// An invalid tuple is the caller's (400); a write that could not be made durable is ours (500).
fn rel_error(e: &std::io::Error) -> Response {
    let status = if e.kind() == std::io::ErrorKind::InvalidInput {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    json_response(status, &serde_json::json!({ "error": e.to_string() }))
}

/// `POST /rel/write` — `DurableRel::relate` (authzed's `WriteRelationships`).
async fn rel_write(state: RelState, req: Request) -> Response {
    let body: RelRequest = match read_json(&req).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let mut g = state.graph.lock().await;
    match g.relate(&body.namespace, &body.object, &body.relation, &body.subject) {
        Ok(changed) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "ok": true, "changed": changed }),
        ),
        Err(e) => rel_error(&e),
    }
}

/// `POST /rel/delete` — `DurableRel::unrelate` (authzed's `DeleteRelationships`).
async fn rel_delete(state: RelState, req: Request) -> Response {
    let body: RelRequest = match read_json(&req).await {
        Ok(b) => b,
        Err(e) => return e,
    };
    let mut g = state.graph.lock().await;
    match g.unrelate(&body.namespace, &body.object, &body.relation, &body.subject) {
        Ok(changed) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "ok": true, "changed": changed }),
        ),
        Err(e) => rel_error(&e),
    }
}

/// `POST /rel/check` — `DurableRel::check` (authzed's `CheckPermission`); the real transitive
/// userset-rewrite walk (FIFO worklist over `Table<String, ()>`), a faithful port of
/// `Iotadb.lean:351-357`'s `reach` per iotadb's own doc comments — not a stub.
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

/// The planner API, when it is configured. It is mounted only with the credential store (the one the listener
/// faces also check), because its approvals and runs mean nothing without knowing who made them. Half a
/// configuration is an error.
fn plan_surface(
    kleis: Option<Arc<std::sync::Mutex<kleis::CredentialStore>>>,
) -> Option<plan_api::PlanApi> {
    let get = |k: &str| {
        std::env::var(k)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let (tenant, executors) = (get("IOTADB_PLAN_TENANT"), get("IOTADB_PLAN_EXECUTORS"));
    if tenant.is_none() && executors.is_none() {
        return None;
    }
    let die = |msg: String| -> ! {
        eprintln!("iotadb-server: {msg}");
        std::process::exit(2);
    };
    let (Some(tenant), Some(executors)) = (tenant, executors) else {
        die("the plan API needs both IOTADB_PLAN_TENANT and IOTADB_PLAN_EXECUTORS".into());
    };
    let Some(kleis) = kleis else {
        die("the plan API needs the kleis credential store and cannot run with IOTADB_ALLOW_UNAUTHENTICATED".into());
    };
    let Some(data) = get("IOTADB_DATA_DIR") else {
        die("the plan API keeps its store under IOTADB_DATA_DIR; set it".into());
    };
    let dir = std::path::Path::new(&data).join("ontology");
    let store = iotadb::open(64, 256, 4096, &dir).unwrap_or_else(|e| {
        die(format!(
            "cannot open the plan store in {}: {e}",
            dir.display()
        ))
    });
    let timeout = get("IOTADB_PLAN_STEP_TIMEOUT_SECS")
        .and_then(|s| s.parse().ok())
        .unwrap_or(60);
    let executor = plan_api::HttpExecutor::load(
        std::path::Path::new(&executors),
        std::time::Duration::from_secs(timeout),
        tokio::runtime::Handle::current(),
    )
    .unwrap_or_else(|e| die(format!("cannot load the executor table: {e}")));
    Some(plan_api::PlanApi::new_shared(
        store,
        Some(dir),
        kleis,
        tenant,
        Arc::new(executor),
    ))
}

fn empty_sql_db() -> SharedSqlDb {
    Arc::new(Mutex::new(wirefold::Table::new()))
}

/// A future that ends when the stop signal fires: stands in for a listener that is not mounted, so the drain can await it.
fn idle_until_stop(
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send>> {
    Box::pin(async move {
        let _ = stop.wait_for(|v| *v).await;
        Ok(())
    })
}

#[tokio::main]
async fn main() {
    let drain_secs = std::env::var("IOTADB_DRAIN_SECS")
        .map(|v| {
            v.parse::<u64>().unwrap_or_else(|_| {
                eprintln!("iotadb-server: invalid IOTADB_DRAIN_SECS");
                std::process::exit(2)
            })
        })
        .unwrap_or(15);
    let metrics = iotadb_server::operations::metrics().clone();
    let mut args = std::env::args().skip(1);
    let http_port: u16 = args.next().and_then(|s| s.parse().ok()).unwrap_or(8080);
    let resp_port: u16 = args.next().and_then(|s| s.parse().ok()).unwrap_or(6379);
    let pg_port: u16 = args.next().and_then(|s| s.parse().ok()).unwrap_or(5432);
    // Where the listeners bind and who may use them, decided before any store is opened. The default is closed:
    // 127.0.0.1, every face behind a kleis key. See `face_auth` and SECURITY.md for the two explicit opt-ins.
    let role = iotadb_server::node_role::NodeRole::parse(
        &std::env::var("IOTADB_NODE_ROLE").unwrap_or_else(|_| "all".into()),
    )
    .unwrap_or_else(|e| {
        eprintln!("iotadb-server: {e}");
        std::process::exit(2)
    });
    let mut cluster = iotadb_server::lake_api::ClusterConfig::from_env().unwrap_or_else(|e| {
        eprintln!("iotadb-server: cluster configuration refused: {e}");
        std::process::exit(2)
    });
    cluster.search_only = matches!(
        role,
        iotadb_server::node_role::NodeRole::Query | iotadb_server::node_role::NodeRole::Coordinator
    );
    let watch_secs = std::env::var("IOTADB_LAKE_WATCH_SECS")
        .map(|v| {
            v.parse::<u64>().unwrap_or_else(|_| {
                eprintln!("iotadb-server: invalid IOTADB_LAKE_WATCH_SECS");
                std::process::exit(2)
            })
        })
        .unwrap_or(0);
    let policy = face_auth::Policy::from_lookup(|k| std::env::var(k).ok()).unwrap_or_else(|e| {
        eprintln!("iotadb-server: {e}");
        std::process::exit(2);
    });
    for w in policy.warnings() {
        eprintln!("{w}");
    }
    // The FIPS mode, decided before any store or socket is opened, like the bind and auth
    // policy. `required` needs an exact CMVP source/identity match plus runtime/provider/TLS
    // checks; `CryptoProvider::fips()` alone is not sufficient. The currently resolved AWS-LC
    // candidate does not match CMVP #5595 and is refused. Unknown mode values are errors, never
    // downgrades. See `docs/FIPS.md`.
    let fips_mode = iotadb::fips::Mode::from_env(|k| std::env::var(k).ok()).unwrap_or_else(|e| {
        eprintln!("iotadb-server: {e}");
        std::process::exit(2);
    });
    // The credential plane uses the exact candidate module only if its source/identity checks
    // match. In permitted mode an unmatched candidate explicitly falls back to the system
    // provider; in required mode it refuses before a credential is opened.
    iotadb::fips::install_credential_provider(fips_mode).unwrap_or_else(|e| {
        eprintln!("iotadb-server: {e}");
        std::process::exit(2);
    });
    // The transport. `required` refuses to serve a remote face in plaintext: a clear socket is
    // not an approved boundary, and a server that called itself FIPS ready while speaking
    // plaintext would be lying.
    let tls_files = tls::TlsFiles::from_env(|k| std::env::var(k).ok()).unwrap_or_else(|e| {
        eprintln!("iotadb-server: {e}");
        std::process::exit(2);
    });
    let transport =
        iotadb::fips::decide_transport(fips_mode, tls_files.is_some()).unwrap_or_else(|e| {
            eprintln!("iotadb-server: {e}");
            std::process::exit(2);
        });
    // Install the provider BEFORE constructing TLS configs: servelet-tls and the RESP/PG TLS
    // faces must use the same selected provider. The status separates the module identity,
    // approved runtime indicators, credential provider, transport, and in-process boundary; it
    // is not a CMVP certification claim.
    let mut fips_status = iotadb::fips::install_default(fips_mode).unwrap_or_else(|e| {
        eprintln!("iotadb-server: {e}");
        std::process::exit(2);
    });
    fips_status.set_transport(transport);
    let tls_config = tls_files.as_ref().map(|files| {
        tls::server_config(files).unwrap_or_else(|e| {
            eprintln!("iotadb-server: {e}");
            std::process::exit(2);
        })
    });
    let bind = policy.bind.clone();
    // The credential store is opened once (kleis locks its directory) and shared by the faces' guard and the plan API.
    let (kleis_store, face_guard) = match &policy.auth {
        face_auth::AuthMode::Kleis { dir, tenant } => {
            let store = kleis::CredentialStore::open(dir).unwrap_or_else(|e| {
                eprintln!("iotadb-server: cannot open the credential store in {dir}: {e}");
                std::process::exit(2);
            });
            let store = Arc::new(std::sync::Mutex::new(store));
            (
                Some(store.clone()),
                Some(Arc::new(face_auth::FaceAuth::new(store, tenant.clone()))),
            )
        }
        face_auth::AuthMode::Unauthenticated => (None, None),
    };
    let access = match &face_guard {
        Some(g) => iotadb::resp::Access::Keyed(g.clone()),
        None => iotadb::resp::Access::Open,
    };

    // Column/fold and vector faces — the monolith's own demo_state so the same `curl` examples iotadb_server.rs documents
    // still work unmodified. The posting face is durable: it replays `posting.log` from IOTADB_DATA_DIR, and its demo
    // corpus exists only in a RAM-only run (IOTADB_EPHEMERAL=1), never mixed into a real data directory.
    let mut http_state = iotadb::http::demo_state();
    match std::env::var("IOTADB_DATA_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
    {
        Some(dir) => {
            let store = iotadb::posting_durable::PostingStore::open(std::path::Path::new(&dir))
                .unwrap_or_else(|e| {
                    eprintln!("iotadb-server: cannot open the posting journal in {dir}: {e}");
                    std::process::exit(2);
                });
            http_state.posting = Arc::new(std::sync::Mutex::new(store));
            // The event log face: replays `<dir>/events/<table>.log`, refusing a history with a hole or mid-file damage.
            let events = iotadb::event_log::EventStore::open(std::path::Path::new(&dir))
                .unwrap_or_else(|e| {
                    eprintln!("iotadb-server: cannot open the event log in {dir}: {e}");
                    std::process::exit(2);
                });
            http_state.events = Arc::new(std::sync::Mutex::new(events));
        }
        None if std::env::var("IOTADB_EPHEMERAL").as_deref() == Ok("1") => {
            eprintln!("iotadb-server: IOTADB_EPHEMERAL=1, the posting face is RAM-only and is lost on exit");
        }
        None => {} // the RESP block below refuses to start without a directory
    }
    // Row face (RESP2).
    // Durable by default: the RESP face (strings, lists, sorted sets, hashes) is journaled in IOTADB_DATA_DIR and replayed on start. A store that
    // quietly starts empty is the failure this guards against, so with no directory the server refuses to start
    // unless IOTADB_EPHEMERAL=1 says RAM-only is what is wanted (tests only).
    let resp_state = Arc::new(
        match std::env::var("IOTADB_DATA_DIR")
            .ok()
            .filter(|d| !d.trim().is_empty())
        {
            Some(dir) => {
                iotadb::resp::open_durable(std::path::Path::new(&dir)).unwrap_or_else(|e| {
                    eprintln!("iotadb-server: cannot open the data directory {dir}: {e}");
                    std::process::exit(2);
                })
            }
            None if std::env::var("IOTADB_EPHEMERAL").as_deref() == Ok("1") => {
                eprintln!("iotadb-server: IOTADB_EPHEMERAL=1, the row face is RAM-only and is lost on exit");
                iotadb::resp::new_ephemeral_state()
            }
            None => {
                eprintln!(
                    "iotadb-server: set IOTADB_DATA_DIR (or IOTADB_EPHEMERAL=1 for a RAM-only run)"
                );
                std::process::exit(2);
            }
        },
    );
    // SQL face (Postgres wire) — starts empty; `CREATE TABLE`/`INSERT` over the wire populate it.
    let pg_db: SharedSqlDb = empty_sql_db();
    // Edge/predicate face — the authzed-style rel-graph, freshly wired to HTTP by this binary.
    let rel_graph = match std::env::var("IOTADB_DATA_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
    {
        Some(dir) => {
            let dir = std::path::Path::new(&dir).join("rel");
            DurableRel::open(&dir).unwrap_or_else(|e| {
                eprintln!(
                    "iotadb-server: cannot open the relation store in {}: {e}",
                    dir.display()
                );
                std::process::exit(2);
            })
        }
        None => {
            eprintln!("iotadb-server: IOTADB_EPHEMERAL=1, the /rel/* face is RAM-only and is lost on exit");
            DurableRel::ephemeral()
        }
    };
    let rel_state = RelState {
        graph: Arc::new(Mutex::new(rel_graph)),
    };

    println!("iotadb-server (node role: {role:?})");
    println!(
        "  HTTP  :{http_port}  (column/fold, vector, posting (durable) faces + /rel/* + /geo/*)"
    );
    for line in policy.banner() {
        println!("{line}");
    }
    for line in fips_status.banner() {
        println!("{line}");
    }
    println!("FIPS  : remote faces are served over {transport}");
    println!("  RESP2 :{resp_port}  (row face — real redis-cli/ioredis compatible)");
    println!("  PG    :{pg_port}  (SQL face — real psql-compatible wire protocol)");

    // Lorelake / S3 / Sharded LXS3 Search face. Loaded BEFORE the HTTP router is built: `iotadb::http::router` mounts `/s3` from
    // `AppState.lake`, so the lake and its directory must be in the state the router is built from. (A second `/s3` nested
    // afterwards is shadowed by the first, which is how an earlier version answered S3 from a RAM-only demo lake.)
    let lake_dir = std::env::var("IOTADB_LAKE_DIR")
        .ok()
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty());
    let enable_s3 = std::env::var("IOTADB_ENABLE_S3").as_deref() == Ok("1");
    let lake_state = if lake_dir.is_some() || enable_s3 || !cluster.peers.is_empty() {
        let (shared_lake, durable_dir) = match &lake_dir {
            Some(dir) => {
                let p = std::path::Path::new(dir);
                // A lake that cannot be read must stop the server, not start it EMPTY: an empty lake answers every
                // search with no hits and looks healthy. `Ok(None)` is the only "no lake here yet".
                let loaded = if cluster.search_only {
                    iotadb::load_search_from_dir(p)
                } else {
                    iotadb::load_from_dir(64, 256, 1024, p)
                }
                .unwrap_or_else(|e| {
                    eprintln!("iotadb-server: cannot load the lake in IOTADB_LAKE_DIR={dir}: {e}");
                    std::process::exit(2);
                });
                let lake = loaded.unwrap_or_else(|| iotadb::Lorelake::new(64, 256, 1024));
                metrics.snapshot(&lake, Some(p));
                (iotadb::Versioned::new(lake), Some(p.to_path_buf()))
            }
            None => (
                iotadb::Versioned::new(iotadb::Lorelake::new(64, 256, 1024)),
                None,
            ),
        };
        http_state.lake = shared_lake.clone();
        http_state.s3_dir = durable_dir.clone();
        Some((shared_lake, durable_dir))
    } else {
        None
    };

    let geo_state = geo::GeoState::default();
    let posting = http_state.posting.clone();
    let mut http_router = iotadb::http::router(http_state)
        .merge(rel_router(rel_state))
        .merge(geo::geo_router(geo_state))
        .merge(iotadb_server::operations::router(
            metrics.clone(),
            role.as_str(),
        ));

    let ontology_lake = lake_state
        .as_ref()
        .map(|(l, _)| l.clone())
        .unwrap_or_else(|| iotadb::Versioned::new(iotadb::Lorelake::with_ontology_defaults()));
    let explorer = iotadb_server::corpus_explorer::Explorer::new(ontology_lake, cluster.clone());
    if let Err(e) = explorer.warm().await {
        eprintln!("iotadb-server: background corpus catalog scheduling failed: {e}; other APIs remain available");
    }
    http_router = http_router
        .merge(explorer.router())
        .merge(iotadb_server::corpus_transform::router(explorer.clone()));
    let ontology_dir = std::env::var("IOTADB_DATA_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .map(|d| std::path::PathBuf::from(d).join("ontology"));
    let ontology = iotadb_server::ontology_api::OntologyApi::open(explorer.clone(), ontology_dir)
        .unwrap_or_else(|e| {
            eprintln!("iotadb-server: ontology store refused: {e}");
            std::process::exit(1)
        });
    http_router = http_router.merge(ontology.router());

    if let Some((shared_lake, durable_dir)) = lake_state {
        let s3_client = match (
            std::env::var("IOTADB_S3_ENDPOINT")
                .ok()
                .filter(|v| !v.trim().is_empty()),
            std::env::var("IOTADB_S3_BUCKET")
                .ok()
                .filter(|v| !v.trim().is_empty()),
        ) {
            (Some(endpoint), Some(bucket)) => {
                let access_key = std::env::var("IOTADB_S3_ACCESS_KEY")
                    .unwrap_or_else(|_| "test-key".to_string());
                let secret_key = std::env::var("IOTADB_S3_SECRET_KEY")
                    .unwrap_or_else(|_| "test-secret".to_string());
                let region =
                    std::env::var("IOTADB_S3_REGION").unwrap_or_else(|_| "auto".to_string());
                iotadb::s3_loop::Client::from_endpoint(
                    &endpoint,
                    bucket,
                    &access_key,
                    &secret_key,
                    &region,
                    4,
                )
                .ok()
                .map(Arc::new)
            }
            _ => None,
        };

        // /s3/* is mounted by `iotadb::http::router` from `http_state`: with a lake directory every S3 write is sealed (fsynced)
        // before it is acknowledged; without one (`IOTADB_ENABLE_S3=1` alone) it is RAM-only.
        if durable_dir.is_none() {
            eprintln!("iotadb-server: the /s3 face has no IOTADB_LAKE_DIR, it is RAM-only and is lost on exit");
        }
        // Mount /lake/:collection/search routes
        if let Some(dir) = &durable_dir {
            iotadb_server::lake_api::watch_lake_catalog(
                shared_lake.clone(),
                dir.clone(),
                watch_secs,
                cluster.search_only,
                Some(explorer.clone()),
            );
        }
        if let Some(dir) = durable_dir.as_ref().filter(|_| !cluster.search_only) {
            http_router = http_router.merge(iotadb_server::hub_api::router(shared_lake.clone(), dir.clone()));
        }
        let lake_router = iotadb_server::lake_api::configured_router_catalog(
            shared_lake.clone(),
            s3_client,
            cluster,
            durable_dir.clone(),
            Some(explorer.clone()),
        );
        http_router = http_router.merge(lake_router);

        match &durable_dir {
            Some(d) => println!("  LAKE  /s3/* object store (every write sealed to {} before it is acknowledged) + POST/GET /lake/:collection/search multi-segment LXS3", d.display()),
            None => println!("  LAKE  /s3/* object store (RAM-only) + POST/GET /lake/:collection/search multi-segment LXS3"),
        }
    }

    if let Some(guard) = &face_guard {
        http_router = http_router.merge(iotadb_server::review_api::router(posting, guard.clone()));
    }
    if let Some(plan) = plan_surface(kleis_store) {
        println!("  PLAN  /plan/v1/* (kleis-authenticated; scopes plan:read plan:write plan:approve plan:run, plus {})", face_auth::ACCESS_SCOPE);
        http_router = http_router.merge(plan.router());
    } else {
        println!("  PLAN  not mounted (set IOTADB_PLAN_TENANT and IOTADB_PLAN_EXECUTORS to enable /plan/v1/*)");
    }
    // The gate goes on the FINAL router: `merge`/`nest` drop a merged router's middlewares, and the fallback makes
    // an unmatched path answer 401 to an unauthenticated caller instead of the bare 404 that would skip the gate.
    http_router = http_router
        .fallback(face_auth::not_found)
        .layer(iotadb_server::node_role::gate(role))
        .layer(iotadb_server::operations::admission(metrics.clone()));
    if let Some(guard) = &face_guard {
        http_router = http_router
            .fallback(face_auth::not_found)
            .layer(face_auth::http_gate(guard.clone()));
    }
    // The three faces. The futures are boxed so that the TLS and the plaintext variants have
    // the same type (each `async fn` has its own opaque future type).
    type IoFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = std::io::Result<()>> + Send>>;
    // The addresses are owned, so the futures do not borrow `bind`.
    let http_addr = (bind.clone(), http_port);
    let resp_addr = (bind.clone(), resp_port);
    let pg_addr = (bind.clone(), pg_port);
    http_router = http_router.layer(iotadb_server::operations::layer(metrics.clone()));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let stop_rx_blob = stop_rx.clone();
    // A dedicated metrics listener (IOTADB_METRICS_PORT): the scrape port a deployment needs
    // without exposing the whole API face on it. It serves only /metrics, /version and /readyz,
    // behind the SAME gate as every other face (kleis key when authentication is on, nothing
    // when IOTADB_ALLOW_UNAUTHENTICATED opted out), and binds the same address (loopback by
    // default). It exists so a separate metrics process is not needed.
    let metrics_port: Option<u16> = std::env::var("IOTADB_METRICS_PORT")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| {
            v.trim().parse().unwrap_or_else(|_| {
                eprintln!("iotadb-server: invalid IOTADB_METRICS_PORT `{v}`");
                std::process::exit(2)
            })
        });
    let metrics_face: IoFuture = match metrics_port {
        Some(port) => {
            let mut router = iotadb_server::operations::router(metrics.clone(), role.as_str())
                .fallback(face_auth::not_found)
                .layer(iotadb_server::operations::admission(metrics.clone()));
            if let Some(guard) = &face_guard {
                router = router
                    .fallback(face_auth::not_found)
                    .layer(face_auth::http_gate(guard.clone()));
            }
            println!("  METRICS :{port}  (/metrics /version /readyz only, same authentication as every other face)");
            Box::pin(iotadb_server::drain::serve(
                (bind.clone(), port),
                router,
                tls_config.clone(),
                stop_rx.clone(),
                std::time::Duration::from_secs(drain_secs),
            ))
        }
        None => idle_until_stop(stop_rx.clone()),
    };
    tokio::pin!(metrics_face);
    let http = iotadb_server::drain::serve(
        http_addr,
        http_router,
        tls_config.clone(),
        stop_rx,
        std::time::Duration::from_secs(drain_secs),
    );
    tokio::pin!(http);
    // The blob face (streaming content-addressed blobs) on its own listener: servelet buffers whole request bodies, so
    // no route on the main HTTP port can stream a PUT (see `blob_http`). Off unless IOTADB_BLOB_PORT is set; it needs
    // IOTADB_DATA_DIR and is mounted only on a node that also serves the write faces (role `all`).
    let blob: IoFuture = {
        let port = std::env::var("IOTADB_BLOB_PORT")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let die = |msg: String| -> ! {
            eprintln!("iotadb-server: {msg}");
            std::process::exit(2)
        };
        match port {
            Some(p) if role == iotadb_server::node_role::NodeRole::All => {
                let port: u16 = p
                    .trim()
                    .parse()
                    .unwrap_or_else(|_| die(format!("invalid IOTADB_BLOB_PORT `{p}`")));
                let Some(dir) = std::env::var("IOTADB_DATA_DIR")
                    .ok()
                    .filter(|d| !d.trim().is_empty())
                else {
                    die("the blob face keeps its store under IOTADB_DATA_DIR; set it".into());
                };
                let params = match std::env::var("IOTADB_BLOB_CHUNK")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                {
                    Some(v) => iotadb::blob::ChunkParams::parse(&v)
                        .unwrap_or_else(|e| die(format!("IOTADB_BLOB_CHUNK: {e}"))),
                    None => iotadb::blob::DEFAULT_CHUNK_PARAMS,
                };
                let max_bytes = std::env::var("IOTADB_BLOB_MAX_BYTES")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .map_or(iotadb_server::blob_http::DEFAULT_MAX_BYTES, |v| {
                        v.trim()
                            .parse()
                            .unwrap_or_else(|_| die("invalid IOTADB_BLOB_MAX_BYTES".into()))
                    });
                let max_conns = std::env::var("IOTADB_BLOB_MAX_CONNS")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .map_or(iotadb_server::blob_http::DEFAULT_MAX_CONNS, |v| {
                        v.trim()
                            .parse()
                            .unwrap_or_else(|_| die("invalid IOTADB_BLOB_MAX_CONNS".into()))
                    });
                let store = iotadb::blob::BlobStore::open(std::path::Path::new(&dir), params)
                    .unwrap_or_else(|e| die(format!("cannot open the blob store in {dir}: {e}")));
                if let Ok(origin) = std::env::var("IOTADB_HUB_BLOB_ORIGIN") {
                    iotadb_server::hub_lfs::install(origin, store.clone(), max_bytes)
                        .unwrap_or_else(|e| die(e.into()));
                }
                if let Some(t) = store.torn_tail() {
                    eprintln!(
                        "iotadb-server: blob journal: {} bytes at offset {} of refs.log were {} and dropped{}",
                        t.bytes,
                        t.offset,
                        if t.zeroed { "a zero-filled tail" } else { "not a whole record (a torn write, or damage to the last record)" },
                        t.copy.as_ref().map_or(String::new(), |c| format!("; a copy is kept in {}", c.display()))
                    );
                }
                println!(
                    "  BLOB  :{port}  (PUT/GET/HEAD/DELETE /blob/<name>, POST /blob/<name>/mount?from=; chunks {}/{}/{} bytes; DELETE drops the name only; space comes back with iotadb-blob-gc)",
                    params.min, params.avg, params.max
                );
                Box::pin(iotadb_server::blob_http::serve(
                    (bind.clone(), port),
                    store,
                    face_guard.clone(),
                    iotadb_server::blob_http::BlobHttpConfig {
                        max_bytes,
                        max_conns,
                    },
                    tls_config.clone(),
                    stop_rx_blob,
                    std::time::Duration::from_secs(drain_secs),
                ))
            }
            Some(_) => {
                println!("  BLOB  not mounted (node role {role:?} does not serve write faces)");
                idle_until_stop(stop_rx_blob)
            }
            None => idle_until_stop(stop_rx_blob),
        }
    };
    tokio::pin!(blob);
    let resp: IoFuture = match tls_config.clone() {
        Some(config) => Box::pin(iotadb::resp::serve_tls(
            resp_addr,
            resp_state,
            access.clone(),
            tokio_rustls::TlsAcceptor::from(config),
        )),
        None => Box::pin(iotadb::resp::serve(resp_addr, resp_state, access.clone())),
    };
    let pg: IoFuture = {
        // The PG face's transport policy: TLS is offered on SSLRequest when a certificate is
        // configured, and IOTADB_PG_REQUIRE_TLS=1 refuses a plaintext session. Requiring TLS
        // without a certificate is a startup error, not a silent fallback to cleartext.
        let transport = iotadb::resp::PgTransport::from_lookup(
            |k| std::env::var(k).ok(),
            tls_config.clone().map(tokio_rustls::TlsAcceptor::from),
        )
        .unwrap_or_else(|e| {
            eprintln!("iotadb-server: {e}");
            std::process::exit(2);
        });
        Box::pin(iotadb::resp::pg_serve_with(
            pg_addr, pg_db, access, transport,
        ))
    };

    // RESP and PG expose mixed read/write commands; dedicated roles are HTTP-only
    // rather than allowing a write bypass around the role's HTTP policy.
    let resp: IoFuture = if role == iotadb_server::node_role::NodeRole::All {
        resp
    } else {
        Box::pin(std::future::pending())
    };
    let pg: IoFuture = if role == iotadb_server::node_role::NodeRole::All {
        pg
    } else {
        Box::pin(std::future::pending())
    };
    tokio::select! {
        r = &mut http => r.expect("iotadb HTTP server"),
        r = &mut blob => r.expect("iotadb blob server"),
        r = resp => r.expect("iotadb RESP server"),
        r = pg => r.expect("iotadb PG-wire server"),
        r = &mut metrics_face => r.expect("iotadb metrics server"),
        signal = iotadb_server::drain::signal() => {
            signal.expect("install shutdown signals");
            metrics.draining.store(true, std::sync::atomic::Ordering::SeqCst);
            stop_tx.send_replace(true);
            http.await.expect("drain HTTP server");
            blob.await.expect("drain blob server");
            metrics_face.await.expect("drain metrics server");
            // Bounded shutdown also applies to spawn_blocking search/reload work: runtime drop
            // otherwise waits forever for a stuck disk operation after the connection timeout.
            std::process::exit(0);
        }
    }
}

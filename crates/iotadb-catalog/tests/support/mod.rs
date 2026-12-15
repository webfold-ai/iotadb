//! The test harness: one catalog, one clock, one principal, and a way to call the REST surface
//! without a socket (the router is served directly — the same `Router::handle` the HTTP server
//! calls, so a route that works here is a route that works over servelet).

#![allow(dead_code)]

use std::sync::Arc;

use iotadb_catalog::creds::{StorageProfile, StoreCredential, VendingService};
use iotadb_catalog::{CatalogSettings, CatalogState};
use serde_json::Value;
use servelet_core::{Method, Request, Response};
use servelet_router::Router;

/// The warehouse (the `{prefix}` segment) the harness serves.
pub const WAREHOUSE: &str = "wh";
/// The profile the harness vends from.
pub const PROFILE: &str = "default";
/// An instant, so every document the catalog produces is the same document every run.
pub const NOW_MS: i64 = 1_700_000_000_000;
/// The bucket/prefix the profile's locations are under.
pub const WAREHOUSE_ROOT: &str = "s3://warehouse/lake/wh";
/// The subject the harness grants everything to.
pub const OWNER: &str = "user:ann";
/// The store credential the profile holds — must never reach the wire.
pub const STORE_ACCESS_KEY: &str = "AKIA-STOREPROFILE-ACCESS";
/// The store secret the profile holds — must never reach the wire.
pub const STORE_SECRET_KEY: &str = "store-profile-secret-never-vended";

/// A reply, parsed.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub raw: String,
    pub body: Option<Value>,
}

impl Reply {
    /// The body as JSON (panics if the reply has none, which is itself the failure under test).
    #[must_use]
    pub fn json(&self) -> &Value {
        self.body.as_ref().expect("a JSON body")
    }

    /// `error.type` from the Iceberg error envelope, or `""`.
    #[must_use]
    pub fn error_type(&self) -> &str {
        self.json()
            .get("error")
            .and_then(|e| e.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// `error.message` from the Iceberg error envelope, or `""`.
    #[must_use]
    pub fn error_message(&self) -> &str {
        self.json()
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }
}

/// The catalog under test.
pub struct Harness {
    pub state: CatalogState,
    pub router: Router,
    pub clock: Arc<iotadb_catalog::FixedClock>,
}

impl std::fmt::Debug for Harness {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Harness")
            .field("state", &self.state)
            .finish()
    }
}

/// A profile whose credentials are recognisable, so a leak is greppable.
#[must_use]
pub fn profile() -> StorageProfile {
    StorageProfile::new(
        PROFILE,
        "warehouse",
        "lake",
        "minio.internal",
        9000,
        "us-east-1",
        true,
        StoreCredential::new(STORE_ACCESS_KEY, STORE_SECRET_KEY),
    )
}

/// A catalog with a pinned clock, an in-memory store, and `user:ann` granted every relation the
/// routes check.
#[must_use]
pub fn harness() -> Harness {
    from_state(CatalogState::in_memory(settings()).expect("the store opens"))
}

/// The same, over a sealed store in `dir`.
#[must_use]
pub fn harness_at(dir: impl Into<std::path::PathBuf>) -> Harness {
    from_state(CatalogState::open(settings(), dir).expect("the store opens"))
}

fn settings() -> CatalogSettings {
    CatalogSettings::new(
        WAREHOUSE,
        PROFILE,
        VendingService::new([profile()], Some(60)),
    )
    .expect("the profile is configured")
}

fn from_state(mut state: CatalogState) -> Harness {
    let clock = Arc::new(iotadb_catalog::FixedClock::new(NOW_MS));
    state = state.with_clock(clock.clone());
    let router = iotadb_catalog::catalog_router(state.clone());
    Harness {
        state,
        router,
        clock,
    }
}

/// Grant a relation on an object.
pub fn grant(harness: &Harness, object: &str, relation: &str, subject: &str) {
    harness
        .state
        .authz()
        .grant(object, relation, subject)
        .expect("the grant is durable");
}

/// Grant `user:ann` every relation the catalog checks, on the warehouse and on `namespace`.
pub fn grant_owner_everything(harness: &Harness, namespace: &str) -> String {
    use iotadb_catalog::{namespace_object, relation, warehouse_object};
    let warehouse = warehouse_object(WAREHOUSE);
    for relation in [relation::LIST_NAMESPACES, relation::CREATE_NAMESPACE] {
        grant(harness, &warehouse, relation, OWNER);
    }
    let namespace_object = namespace_object(namespace);
    for relation in [
        relation::READ,
        relation::WRITE,
        relation::DROP,
        relation::LIST_TABLES,
        relation::CREATE_TABLE,
    ] {
        grant(harness, &namespace_object, relation, OWNER);
    }
    namespace_object
}

impl Harness {
    /// Grant `user:ann` the three table relations on one concrete table.
    pub fn grant_table(&self, namespace: &str, table: &str) {
        use iotadb_catalog::{relation, table_object};
        let object = table_object(namespace, table);
        for relation in [relation::READ, relation::WRITE, relation::DROP] {
            grant(self, &object, relation, OWNER);
        }
    }

    /// Send a request as the owner.
    pub async fn call(&self, method: Method, path: &str, body: Option<Value>) -> Reply {
        self.call_as(Some(OWNER), method, path, body, &[]).await
    }

    /// Send a request as `subject` (`None` = no principal header at all).
    pub async fn call_as(
        &self,
        subject: Option<&str>,
        method: Method,
        path: &str,
        body: Option<Value>,
        headers: &[(&str, &str)],
    ) -> Reply {
        let mut request = Request::new(method, servelet_core::parse_uri(path).expect("a URI"));
        if let Some(subject) = subject {
            request = request.with_header(
                "x-iceberg-principal",
                iotadb::http_stack::header_value(subject),
            );
        }
        for (name, value) in headers {
            request = request.with_header(
                servelet_core::HeaderName::try_from(*name).expect("a header name"),
                iotadb::http_stack::header_value(*value),
            );
        }
        if let Some(body) = body {
            request = request.with_body(serde_json::to_vec(&body).expect("a JSON body"));
        }
        let response: Response = self.router.handle(request).await;
        Reply::from(response)
    }

    // ── the scenario the tests and the fixture generator share ──────────────

    /// `POST /v1/{prefix}/namespaces`.
    pub async fn create_namespace(&self, namespace: &str) -> Reply {
        self.call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/namespaces"),
            Some(serde_json::json!({ "namespace": [namespace], "properties": { "owner": "ann" } })),
        )
        .await
    }

    /// `POST /v1/{prefix}/namespaces/{namespace}/tables` with a one-column schema.
    pub async fn create_table(&self, namespace: &str, table: &str) -> Reply {
        self.call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/namespaces/{namespace}/tables"),
            Some(serde_json::json!({
                "name": table,
                "schema": {
                    "type": "struct",
                    "schema-id": 0,
                    "fields": [
                        { "id": 1, "name": "id", "required": true, "type": "long" },
                        { "id": 2, "name": "data", "required": false, "type": "string" }
                    ]
                }
            })),
        )
        .await
    }
}
impl From<Response> for Reply {
    fn from(response: Response) -> Self {
        let status = response.status().as_u16();
        let bytes = response.stream_body();
        let raw = String::from_utf8_lossy(&bytes).to_string();
        let body = if raw.trim().is_empty() {
            None
        } else {
            serde_json::from_str(&raw).ok()
        };
        Self { status, raw, body }
    }
}

/// A scratch directory that a test can seal a store into.
#[must_use]
pub fn scratch_dir(label: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "iotadb-catalog-{label}-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

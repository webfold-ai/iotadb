//! The catalog's REST surface, served over servelet.
//!
//! # Shape
//!
//! One [`Router`] per catalog, registered from the path templates in
//! [`crate::conformance::path`] — the same constants [`crate::conformance::CONTRACT`] is built
//! from, so a route cannot be added to one and forgotten in the other. The router is nested under
//! `/v1` and carries the catalog state through `with_state`, so a handler is
//! `async fn(Request) -> Response` — an axum handler in everything but the extractor sugar, which
//! is what `servelet-router` *is*.
//!
//! # Every route does four things, in this order
//!
//! 1. **Resolve the warehouse** — the `{prefix}` segment names one. An unknown prefix is
//!    `NoSuchWarehouseException`, before anything reads a body.
//! 2. **Authorize** — one `check` on the edge face ([`crate::authz`]), for the object this route
//!    acts on and the relation it needs.
//! 3. **Do the work** — against [`crate::store`], which seals before it returns.
//! 4. **Answer in the pinned contract's shape** — [`crate::rest`], and for a table, with
//!    credentials vended for exactly that table's location.
//!
//! # What is deliberately absent
//!
//! Views, `ReportMetrics`, `CommitTransaction`, the S3 signer, and the plan/scan endpoints. Also
//! two *parameters* the contract allows and this catalog refuses rather than accepts-and-ignores:
//! `purgeRequested=true` on a table drop (object deletion is the lake's seal, not the catalog's) and
//! `stage-create: true` (a staged create only means something with a transaction commit, which is
//! not implemented). Both answer `400` naming what is missing, in the report and in the code.

use std::collections::HashMap;
use std::sync::Arc;

use iceberg::spec::{FormatVersion, TableMetadata, TableMetadataBuilder};
use iceberg::{NamespaceIdent, TableCreation, TableIdent};
use servelet_core::{Method, Request, Response, StatusCode};
use servelet_router::{PathParams, Router};
use uuid::Uuid;

use crate::authz::{
    namespace_object, relation, table_object, warehouse_object, EdgeAuthz, Principal,
};
use crate::clock::{Clock, SystemClock};
use crate::conformance::{path, ROUTE_NOT_IMPLEMENTED};
use crate::creds::{StorageProfile, VendingService};
use crate::error::{CatalogError, CatalogResult};
use crate::ident::{decode_namespace, decode_segment, encode_namespace};
use crate::rest::{
    CatalogConfig, CommitTableRequest, CommitTableResponse, CreateNamespaceRequest,
    CreateNamespaceResponse, CreateTableRequest, GetNamespaceResponse, IcebergErrorResponse,
    ListNamespacesResponse, ListTablesResponse, LoadCredentialsResponse, LoadTableResult,
    RegisterTableRequest, RenameTableRequest, UpdateNamespacePropertiesRequest,
    UpdateNamespacePropertiesResponse,
};
use crate::store::{CatalogStore, NamespaceRow, TableRow, WarehouseRow};

/// Where the Iceberg REST surface is mounted. lakekeeper mounts the same routes under
/// `/catalog/v1`; the base is configuration, the paths are the contract.
pub const BASE_PATH: &str = "/v1";

/// A fixed UUID namespace for the deterministic ids this catalog derives (never random ones that
/// a fixture would have to treat as volatile).
const CATALOG_UUID_NAMESPACE: Uuid = Uuid::from_bytes([
    0x6a, 0x0d, 0x1c, 0x4b, 0x9e, 0x11, 0x4f, 0x0a, 0x8f, 0x71, 0x2b, 0x0e, 0x51, 0x7a, 0x1c, 0x01,
]);

/// The header lakekeeper uses to ask for vended credentials on a table load.
pub const DATA_ACCESS_HEADER: &str = "x-iceberg-access-delegation";
/// The header the edge face injects with the authenticated subject.
pub const PRINCIPAL_HEADER: &str = "x-iceberg-principal";

/// The catalog's configuration.
#[derive(Debug, Clone)]
pub struct CatalogSettings {
    /// The warehouse this catalog serves: the `{prefix}` its routes answer for.
    pub warehouse: String,
    /// The storage profile tables of this warehouse are written through.
    pub storage_profile: String,
    /// The vending service: the profiles, and how long a vend lives.
    pub vending: VendingService,
}

impl CatalogSettings {
    /// Settings for one warehouse on one profile.
    ///
    /// # Errors
    ///
    /// The profile name is not among the service's profiles.
    pub fn new(
        warehouse: impl Into<String>,
        storage_profile: impl Into<String>,
        vending: VendingService,
    ) -> CatalogResult<Self> {
        let warehouse = warehouse.into();
        let storage_profile = storage_profile.into();
        if vending.profile(&storage_profile).is_none() {
            return Err(CatalogError::Internal(format!(
                "storage profile `{storage_profile}` is not configured"
            )));
        }
        Ok(Self {
            warehouse,
            storage_profile,
            vending,
        })
    }
}

/// Everything a handler needs: the configuration, the metadata store, the edge face and a clock.
#[derive(Clone)]
pub struct CatalogState {
    settings: Arc<CatalogSettings>,
    store: CatalogStore,
    authz: EdgeAuthz,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for CatalogState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CatalogState")
            .field("warehouse", &self.settings.warehouse)
            .field("storage_profile", &self.settings.storage_profile)
            .field("durable", &self.store.is_durable())
            .finish()
    }
}

impl CatalogState {
    /// A catalog whose metadata is in memory only.
    ///
    /// # Errors
    ///
    /// The warehouse binding could not be recorded.
    pub fn in_memory(settings: CatalogSettings) -> CatalogResult<Self> {
        Self::with_store(settings, CatalogStore::ephemeral())
    }

    /// A catalog whose metadata is sealed to `dir`.
    ///
    /// # Errors
    ///
    /// The directory cannot be read, or the warehouse binding could not be recorded.
    pub fn open(
        settings: CatalogSettings,
        dir: impl Into<std::path::PathBuf>,
    ) -> CatalogResult<Self> {
        let store = CatalogStore::open(dir)?;
        Self::with_store(settings, store)
    }

    fn with_store(settings: CatalogSettings, store: CatalogStore) -> CatalogResult<Self> {
        let settings = Arc::new(settings);
        let authz = EdgeAuthz::ephemeral(&settings.warehouse);
        let state = Self {
            settings,
            store,
            authz,
            clock: Arc::new(SystemClock),
        };
        state.store.put_warehouse(&WarehouseRow {
            warehouse: state.settings.warehouse.clone(),
            storage_profile: state.settings.storage_profile.clone(),
        })?;
        Ok(state)
    }

    /// Use a given edge face (a shared, durable relation store).
    #[must_use]
    pub fn with_authz(mut self, authz: EdgeAuthz) -> Self {
        self.authz = authz;
        self
    }

    /// Use a given clock (a pinned one, in a test).
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// The edge face.
    #[must_use]
    pub fn authz(&self) -> &EdgeAuthz {
        &self.authz
    }

    /// The metadata store.
    #[must_use]
    pub fn store(&self) -> &CatalogStore {
        &self.store
    }

    /// The configuration.
    #[must_use]
    pub fn settings(&self) -> &CatalogSettings {
        &self.settings
    }

    /// The clock.
    #[must_use]
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }

    /// The storage profile a `{prefix}` resolves to, or `NoSuchWarehouseException`.
    fn profile(&self, prefix: &str) -> CatalogResult<&StorageProfile> {
        let row = self
            .store
            .warehouse(prefix)
            .ok_or_else(|| CatalogError::NoSuchWarehouse(prefix.to_string()))?;
        self.settings
            .vending
            .profile(&row.storage_profile)
            .ok_or_else(|| {
                CatalogError::Internal(format!(
                    "storage profile `{}` is not configured",
                    row.storage_profile
                ))
            })
    }

    /// The address a table's metadata document is published at.
    ///
    /// Deterministic in `(table, version)` — the version is Iceberg's `<version>-<uuid>`, and the
    /// uuid is derived rather than random so the same commit produces the same address twice. Only
    /// the document's `table-uuid` is left to the pinned crate's own v7 mint.
    #[must_use]
    pub fn metadata_location(
        profile: &StorageProfile,
        warehouse: &str,
        namespace: &[String],
        table: &str,
        version: i64,
    ) -> String {
        let location = profile.table_location(warehouse, namespace, table);
        let key = format!("{warehouse}/{}/{table}@{version}", namespace.join("."));
        let id = Uuid::new_v5(&CATALOG_UUID_NAMESPACE, key.as_bytes());
        format!("{location}/metadata/{version:05}-{id}.metadata.json")
    }
}

// ── the router ──────────────────────────────────────────────────────────────

/// Build the catalog's router: every route in [`crate::conformance::CONTRACT`], under `/v1`.
#[must_use]
pub fn catalog_router(state: CatalogState) -> Router {
    let routes = Router::new()
        .route(Method::GET, router_path(path::CONFIG), get_config)
        .route(Method::GET, router_path(path::NAMESPACES), list_namespaces)
        .route(
            Method::POST,
            router_path(path::NAMESPACES),
            create_namespace,
        )
        .route(Method::GET, router_path(path::NAMESPACE), load_namespace)
        .route(Method::HEAD, router_path(path::NAMESPACE), namespace_exists)
        .route(Method::DELETE, router_path(path::NAMESPACE), drop_namespace)
        .route(
            Method::POST,
            router_path(path::NAMESPACE_PROPERTIES),
            update_namespace_properties,
        )
        .route(Method::GET, router_path(path::TABLES), list_tables)
        .route(Method::POST, router_path(path::TABLES), create_table)
        .route(Method::GET, router_path(path::TABLE), load_table)
        .route(Method::HEAD, router_path(path::TABLE), table_exists)
        .route(Method::POST, router_path(path::TABLE), commit_table)
        .route(Method::DELETE, router_path(path::TABLE), drop_table)
        .route(
            Method::GET,
            router_path(path::TABLE_CREDENTIALS),
            load_table_credentials,
        )
        .route(Method::POST, router_path(path::REGISTER), register_table)
        .route(Method::POST, router_path(path::RENAME_TABLE), rename_table);

    Router::new()
        .nest(BASE_PATH, routes)
        .fallback(route_not_implemented)
        .with_state(state)
}

/// The contract spells a path parameter `{prefix}` (that is what the OpenAPI documents);
/// `servelet-router` spells it `:prefix`. One adapter, in one place, so the contract keeps the
/// pinned revision's spelling and the router gets the one it matches on.
fn router_path(contract_path: &str) -> String {
    contract_path.replace('{', ":").replace('}', "")
}

/// The fallback: a route nobody registered answers with its own error type, so a conformance check
/// can tell "this route does not exist" from "this route answered 404 about a resource".
async fn route_not_implemented(req: Request) -> Response {
    json(
        StatusCode::NOT_FOUND,
        &IcebergErrorResponse {
            error: crate::rest::ErrorModel {
                message: format!("no route registered for {} {}", req.method(), req.path()),
                r#type: ROUTE_NOT_IMPLEMENTED.to_string(),
                code: 404,
                stack: Vec::new(),
            },
        },
    )
}

// ── request helpers ─────────────────────────────────────────────────────────

fn state(req: &Request) -> &CatalogState {
    req.app_data::<CatalogState>()
        .expect("the catalog router injects CatalogState")
}

fn response_status(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn json<T: serde::Serialize>(status: StatusCode, body: &T) -> Response {
    match serde_json::to_vec(body) {
        Ok(bytes) => Response::new(status, bytes).with_header("content-type", iotadb::http_stack::header_value("application/json")),
        Err(e) => Response::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{{\"error\":{{\"message\":\"{e}\",\"type\":\"SerializationError\",\"code\":500}}}}"),
        ),
    }
}

fn json_ok<T: serde::Serialize>(body: &T) -> Response {
    json(StatusCode::OK, body)
}

fn no_content() -> Response {
    Response::new(StatusCode::NO_CONTENT, Vec::new())
}

fn error_response(error: &CatalogError) -> Response {
    json(response_status(error.status()), &error.to_response())
}

fn body_json<T: serde::de::DeserializeOwned>(req: &Request) -> CatalogResult<T> {
    if req.body().is_empty() {
        return Err(CatalogError::BadRequest(
            "a JSON body is required".to_string(),
        ));
    }
    serde_json::from_slice(req.body()).map_err(|e| CatalogError::BadRequest(e.to_string()))
}

fn path_param(req: &Request, name: &str) -> Option<String> {
    req.extensions()
        .get::<PathParams>()
        .and_then(|params| params.get(name).map(ToString::to_string))
}

fn prefix(req: &Request) -> CatalogResult<String> {
    Ok(decode_segment(&path_param(req, "prefix").ok_or_else(
        || CatalogError::BadRequest("the `{prefix}` segment is missing".to_string()),
    )?))
}

fn namespace_parts(req: &Request) -> CatalogResult<Vec<String>> {
    let raw = path_param(req, "namespace").ok_or_else(|| {
        CatalogError::BadRequest("the `{namespace}` segment is missing".to_string())
    })?;
    decode_namespace(&raw)
        .ok_or_else(|| CatalogError::BadRequest(format!("`{raw}` is not a namespace identifier")))
}

fn table_name(req: &Request) -> CatalogResult<String> {
    Ok(decode_segment(&path_param(req, "table").ok_or_else(
        || CatalogError::BadRequest("the `{table}` segment is missing".to_string()),
    )?))
}

fn query(req: &Request) -> Vec<(String, String)> {
    req.uri()
        .path_and_query()
        .split_once('?')
        .map(|(_, q)| {
            q.split('&')
                .filter(|pair| !pair.is_empty())
                .map(|pair| match pair.split_once('=') {
                    Some((k, v)) => (decode_segment(k), decode_segment(v)),
                    None => (decode_segment(pair), String::new()),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn query_flag(req: &Request, name: &str) -> Option<bool> {
    query(req)
        .into_iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| matches!(v.as_str(), "true" | "1" | "yes"))
}

fn header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.headers().get(name).and_then(|v| v.to_str().ok())
}

fn principal(req: &Request) -> Option<Principal> {
    Principal::from_headers(req.headers())
}

fn wants_vended_credentials(req: &Request) -> bool {
    header(req, DATA_ACCESS_HEADER)
        .map(|v| v.split(',').any(|part| part.trim() == "vended-credentials"))
        .unwrap_or(false)
}

fn namespace_ident(parts: &[String]) -> CatalogResult<NamespaceIdent> {
    NamespaceIdent::from_vec(parts.to_vec())
        .map_err(|e| CatalogError::BadRequest(format!("invalid namespace: {e}")))
}

fn namespace_row(
    state: &CatalogState,
    warehouse: &str,
    parts: &[String],
) -> CatalogResult<NamespaceRow> {
    state.store.namespace(warehouse, parts).ok_or_else(|| {
        CatalogError::NoSuchNamespace(format!("{warehouse}/{}", encode_namespace(parts)))
    })
}

fn table_row(
    state: &CatalogState,
    warehouse: &str,
    parts: &[String],
    name: &str,
) -> CatalogResult<TableRow> {
    state
        .store
        .table(warehouse, parts, name)
        .ok_or_else(|| CatalogError::NoSuchTable(ident(parts, name)))
}

fn ident(parts: &[String], name: &str) -> String {
    format!("{}.{name}", parts.join("."))
}

fn table_metadata(row: &TableRow) -> CatalogResult<TableMetadata> {
    serde_json::from_str(&row.metadata).map_err(|e| {
        CatalogError::Internal(format!(
            "the stored metadata document for `{}` is unreadable: {e}",
            row.name
        ))
    })
}

// ── GET /v1/config ─────────────────────────────────────────────────────────

async fn get_config(req: Request) -> Response {
    let state = state(&req);
    // The endpoint list is the contract, not a second list that can drift from it.
    let config = CatalogConfig {
        overrides: HashMap::new(),
        defaults: HashMap::from([("warehouse".to_string(), state.settings.warehouse.clone())]),
        endpoints: crate::conformance::endpoints(),
        idempotency_key_lifetime: None,
    };
    json_ok(&config)
}

// ── namespaces ─────────────────────────────────────────────────────────────

async fn list_namespaces(req: Request) -> Response {
    match list_namespaces_inner(&req) {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

fn list_namespaces_inner(req: &Request) -> CatalogResult<ListNamespacesResponse> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &warehouse_object(&warehouse),
        relation::LIST_NAMESPACES,
    )?;

    let parent = query(req)
        .into_iter()
        .find(|(k, _)| k == "parent")
        .map(|(_, v)| {
            decode_namespace(&v)
                .ok_or_else(|| CatalogError::BadRequest(format!("`{v}` is not a parent namespace")))
        })
        .transpose()?;

    let rows = state.store.namespaces(&warehouse, parent.as_deref());
    let namespaces = rows
        .iter()
        .map(|row| namespace_ident(&row.parts))
        .collect::<CatalogResult<Vec<_>>>()?;
    Ok(ListNamespacesResponse {
        next_page_token: None,
        namespaces: Arc::new(namespaces),
        namespace_uuids: None,
        protection_status: None,
    })
}

async fn create_namespace(req: Request) -> Response {
    match create_namespace_inner(&req).await {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

async fn create_namespace_inner(req: &Request) -> CatalogResult<CreateNamespaceResponse> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    // Authorization first: an unauthenticated caller is told *that*, and never gets its body
    // parsed (a bad body must not look like a permission answer, and a good one must not be
    // processed for someone who may not).
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &warehouse_object(&warehouse),
        relation::CREATE_NAMESPACE,
    )?;
    let body: CreateNamespaceRequest = body_json(req)?;

    let parts = body.namespace.clone().inner();
    if state.store.namespace(&warehouse, &parts).is_some() {
        return Err(CatalogError::NamespaceAlreadyExists(encode_namespace(
            &parts,
        )));
    }
    if let Some(parent) = body.namespace.parent() {
        let parent_parts = parent.inner();
        if state.store.namespace(&warehouse, &parent_parts).is_none() {
            return Err(CatalogError::NoSuchNamespace(encode_namespace(
                &parent_parts,
            )));
        }
    }

    let mut row = NamespaceRow {
        warehouse: warehouse.clone(),
        parts: parts.clone(),
        properties: Vec::new(),
        created_ms: state.now_ms(),
    };
    row.set_properties(&body.properties.clone().unwrap_or_default());
    state.store.put_namespace(&row)?;
    state.store.mirror().await?;

    Ok(CreateNamespaceResponse {
        namespace: namespace_ident(&parts)?,
        properties: Some(row.properties_map()),
    })
}

async fn load_namespace(req: Request) -> Response {
    match load_namespace_inner(&req) {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

fn load_namespace_inner(req: &Request) -> CatalogResult<GetNamespaceResponse> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &namespace_object(&encode_namespace(&parts)),
        relation::READ,
    )?;
    let row = namespace_row(state, &warehouse, &parts)?;
    Ok(GetNamespaceResponse {
        namespace: namespace_ident(&parts)?,
        // A namespace has no stable uuid in this catalog: it is its name, and a rename is
        // a delete plus a create. `return-uuid` therefore documents itself as unsupported by
        // answering null rather than inventing an id that nothing else would ever match.
        namespace_uuid: None,
        properties: Some(Arc::new(row.properties_map())),
    })
}

async fn namespace_exists(req: Request) -> Response {
    match namespace_exists_inner(&req) {
        Ok(()) => no_content(),
        Err(e) => error_response(&e),
    }
}

fn namespace_exists_inner(req: &Request) -> CatalogResult<()> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &namespace_object(&encode_namespace(&parts)),
        relation::READ,
    )?;
    namespace_row(state, &warehouse, &parts).map(|_| ())
}

async fn drop_namespace(req: Request) -> Response {
    match drop_namespace_inner(&req).await {
        Ok(()) => no_content(),
        Err(e) => error_response(&e),
    }
}

async fn drop_namespace_inner(req: &Request) -> CatalogResult<()> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &namespace_object(&encode_namespace(&parts)),
        relation::DROP,
    )?;
    namespace_row(state, &warehouse, &parts)?;

    if query_flag(req, "recursive").unwrap_or(false) {
        return Err(CatalogError::BadRequest(
            "`recursive=true` is not implemented: a recursive namespace drop would delete the \
             tables under it, and object deletion belongs to the lake's seal"
                .to_string(),
        ));
    }
    if state.store.has_child_namespaces(&warehouse, &parts) {
        return Err(CatalogError::NamespaceNotEmpty(encode_namespace(&parts)));
    }
    if !state.store.tables(&warehouse, &parts).is_empty() {
        return Err(CatalogError::NamespaceNotEmpty(encode_namespace(&parts)));
    }
    state.store.delete_namespace(&warehouse, &parts)?;
    state.store.mirror().await?;
    Ok(())
}

async fn update_namespace_properties(req: Request) -> Response {
    match update_namespace_properties_inner(&req).await {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

async fn update_namespace_properties_inner(
    req: &Request,
) -> CatalogResult<UpdateNamespacePropertiesResponse> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &namespace_object(&encode_namespace(&parts)),
        relation::WRITE,
    )?;
    let body: UpdateNamespacePropertiesRequest = body_json(req)?;

    let mut row = namespace_row(state, &warehouse, &parts)?;
    let mut properties = row.properties_map();
    let mut updated = Vec::new();
    for (key, value) in body.updates.clone().unwrap_or_default() {
        properties.insert(key.clone(), value);
        updated.push(key);
    }
    let mut removed = Vec::new();
    let mut missing = Vec::new();
    for key in body.removals.clone().unwrap_or_default() {
        if properties.remove(&key).is_some() {
            removed.push(key);
        } else {
            missing.push(key);
        }
    }
    updated.sort();
    removed.sort();
    missing.sort();
    row.set_properties(&properties);
    state.store.put_namespace(&row)?;
    state.store.mirror().await?;

    Ok(UpdateNamespacePropertiesResponse {
        updated,
        removed,
        missing: if missing.is_empty() {
            None
        } else {
            Some(missing)
        },
    })
}

// ── tables ─────────────────────────────────────────────────────────────────

async fn list_tables(req: Request) -> Response {
    match list_tables_inner(&req) {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

fn list_tables_inner(req: &Request) -> CatalogResult<ListTablesResponse> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &namespace_object(&encode_namespace(&parts)),
        relation::LIST_TABLES,
    )?;
    namespace_row(state, &warehouse, &parts)?;

    let rows = state.store.tables(&warehouse, &parts);
    let mut identifiers = Vec::with_capacity(rows.len());
    for row in &rows {
        identifiers.push(TableIdent::new(
            namespace_ident(&row.namespace)?,
            row.name.clone(),
        ));
    }
    Ok(ListTablesResponse {
        next_page_token: None,
        identifiers: Arc::new(identifiers),
        table_uuids: None,
        protection_status: None,
    })
}

async fn create_table(req: Request) -> Response {
    match create_table_inner(&req).await {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

async fn create_table_inner(req: &Request) -> CatalogResult<LoadTableResult> {
    let state = state(req);
    let warehouse = prefix(req)?;
    let profile = state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &namespace_object(&encode_namespace(&parts)),
        relation::CREATE_TABLE,
    )?;
    namespace_row(state, &warehouse, &parts)?;
    let body: CreateTableRequest = body_json(req)?;

    if body.stage_create == Some(true) {
        return Err(CatalogError::BadRequest(
            "`stage-create: true` is not implemented: a staged create is only meaningful with a \
             transaction commit, which this catalog does not serve yet"
                .to_string(),
        ));
    }
    if state.store.table(&warehouse, &parts, &body.name).is_some() {
        return Err(CatalogError::TableAlreadyExists(ident(&parts, &body.name)));
    }

    let location = body
        .location
        .clone()
        .unwrap_or_else(|| profile.table_location(&warehouse, &parts, &body.name));
    let creation = TableCreation {
        name: body.name.clone(),
        location: Some(location),
        schema: body.schema.clone(),
        partition_spec: body.partition_spec.clone(),
        sort_order: body.write_order.clone(),
        properties: body.properties.clone().unwrap_or_default(),
        format_version: FormatVersion::V2,
    };
    let now = state.now_ms();
    let builder = TableMetadataBuilder::from_table_creation(creation)?.set_last_updated_ms(now);
    let metadata = builder.build()?.metadata;
    let metadata_location =
        CatalogState::metadata_location(profile, &warehouse, &parts, &body.name, 0);

    let row = TableRow {
        warehouse: warehouse.clone(),
        namespace: parts.clone(),
        name: body.name.clone(),
        metadata_location: metadata_location.clone(),
        metadata: serde_json::to_string(&metadata)?,
        version: 0,
        created_ms: now,
        updated_ms: now,
    };
    state.store.put_table(&row)?;
    state.store.mirror().await?;

    let storage_credentials = if wants_vended_credentials(req) {
        let vended = state.settings.vending.issue(
            &state.store,
            profile,
            &warehouse,
            &parts,
            &body.name,
            now,
        )?;
        Some(vec![state.settings.vending.document(profile, &vended)])
    } else {
        None
    };

    Ok(LoadTableResult {
        metadata_location: Some(metadata_location),
        metadata: Arc::new(metadata),
        config: None,
        storage_credentials,
    })
}

async fn load_table(req: Request) -> Response {
    match load_table_inner(&req) {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

fn load_table_inner(req: &Request) -> CatalogResult<LoadTableResult> {
    let state = state(req);
    let warehouse = prefix(req)?;
    let profile = state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let name = table_name(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &table_object(&encode_namespace(&parts), &name),
        relation::READ,
    )?;
    let row = table_row(state, &warehouse, &parts, &name)?;
    let metadata = table_metadata(&row)?;

    let storage_credentials = if wants_vended_credentials(req) {
        let vended = state.settings.vending.issue(
            &state.store,
            profile,
            &warehouse,
            &parts,
            &name,
            state.now_ms(),
        )?;
        Some(vec![state.settings.vending.document(profile, &vended)])
    } else {
        None
    };

    Ok(LoadTableResult {
        metadata_location: Some(row.metadata_location),
        metadata: Arc::new(metadata),
        config: None,
        storage_credentials,
    })
}

async fn table_exists(req: Request) -> Response {
    match table_exists_inner(&req) {
        Ok(()) => no_content(),
        Err(e) => error_response(&e),
    }
}

fn table_exists_inner(req: &Request) -> CatalogResult<()> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let name = table_name(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &table_object(&encode_namespace(&parts), &name),
        relation::READ,
    )?;
    table_row(state, &warehouse, &parts, &name).map(|_| ())
}

async fn commit_table(req: Request) -> Response {
    match commit_table_inner(&req).await {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

async fn commit_table_inner(req: &Request) -> CatalogResult<CommitTableResponse> {
    let state = state(req);
    let warehouse = prefix(req)?;
    let profile = state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let name = table_name(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &table_object(&encode_namespace(&parts), &name),
        relation::WRITE,
    )?;
    let row = table_row(state, &warehouse, &parts, &name)?;
    let body: CommitTableRequest = body_json(req)?;

    if let Some(identifier) = &body.identifier {
        let given = identifier.namespace.clone().inner();
        if given != parts || identifier.name != name {
            return Err(CatalogError::BadRequest(format!(
                "the commit's identifier `{}.{}` is not the table in the path",
                given.join("."),
                identifier.name
            )));
        }
    }

    let current = table_metadata(&row)?;
    // Requirements are checked against the metadata the client saw, before any update is applied:
    // that is what makes a stale commit fail instead of silently overwriting a concurrent one.
    for requirement in &body.requirements {
        requirement
            .check(Some(&current))
            .map_err(|e| CatalogError::CommitFailed(e.to_string()))?;
    }

    let mut builder = current
        .clone()
        .into_builder(Some(row.metadata_location.clone()))
        .set_last_updated_ms(state.now_ms());
    for update in body.updates {
        builder = update.apply(builder)?;
    }
    let metadata = builder.build()?.metadata;
    let version = row.version + 1;
    let metadata_location =
        CatalogState::metadata_location(profile, &warehouse, &parts, &name, version);

    let updated = TableRow {
        warehouse: row.warehouse.clone(),
        namespace: row.namespace.clone(),
        name: row.name.clone(),
        metadata_location: metadata_location.clone(),
        metadata: serde_json::to_string(&metadata)?,
        version,
        created_ms: row.created_ms,
        updated_ms: state.now_ms(),
    };
    state.store.put_table(&updated)?;
    state.store.mirror().await?;

    Ok(CommitTableResponse {
        metadata_location,
        metadata: Arc::new(metadata),
        config: None,
    })
}

async fn drop_table(req: Request) -> Response {
    match drop_table_inner(&req).await {
        Ok(()) => no_content(),
        Err(e) => error_response(&e),
    }
}

async fn drop_table_inner(req: &Request) -> CatalogResult<()> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let name = table_name(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &table_object(&encode_namespace(&parts), &name),
        relation::DROP,
    )?;
    table_row(state, &warehouse, &parts, &name)?;

    if query_flag(req, "purgeRequested").unwrap_or(false) {
        return Err(CatalogError::BadRequest(
            "`purgeRequested=true` is not implemented: deleting a table's objects is the lake's \
             seal job, not the catalog's"
                .to_string(),
        ));
    }
    state.store.delete_table(&warehouse, &parts, &name)?;
    state.store.mirror().await?;
    Ok(())
}

async fn load_table_credentials(req: Request) -> Response {
    match load_table_credentials_inner(&req) {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

fn load_table_credentials_inner(req: &Request) -> CatalogResult<LoadCredentialsResponse> {
    let state = state(req);
    let warehouse = prefix(req)?;
    let profile = state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let name = table_name(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &table_object(&encode_namespace(&parts), &name),
        relation::READ,
    )?;
    table_row(state, &warehouse, &parts, &name)?;

    let vended = state.settings.vending.issue(
        &state.store,
        profile,
        &warehouse,
        &parts,
        &name,
        state.now_ms(),
    )?;
    Ok(LoadCredentialsResponse {
        storage_credentials: vec![state.settings.vending.document(profile, &vended)],
    })
}

async fn register_table(req: Request) -> Response {
    match register_table_inner(&req).await {
        Ok(response) => json_ok(&response),
        Err(e) => error_response(&e),
    }
}

async fn register_table_inner(req: &Request) -> CatalogResult<LoadTableResult> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let parts = namespace_parts(req)?;
    let who = principal(req);
    state.authz.require(
        who.as_ref(),
        &namespace_object(&encode_namespace(&parts)),
        relation::CREATE_TABLE,
    )?;
    namespace_row(state, &warehouse, &parts)?;
    let body: RegisterTableRequest = body_json(req)?;

    let existing = state.store.table(&warehouse, &parts, &body.name);
    if existing.is_some() && !body.overwrite {
        return Err(CatalogError::TableAlreadyExists(ident(&parts, &body.name)));
    }

    // Register adopts a metadata document the lake already holds. In this deployment the document
    // *is* a row body in the lake, so the lookup is the lake's own index — there is no object-GET
    // path in the catalog, and inventing one would put a second reader in front of the store.
    let source = state
        .store
        .tables_in_warehouse(&warehouse)
        .into_iter()
        .find(|row| row.metadata_location == body.metadata_location)
        .ok_or_else(|| {
            CatalogError::BadRequest(format!(
                "`{}` is not a metadata document this lake holds; `register` adopts a document the \
                 lake already has (a metadata file that exists only in the object store is the \
                 seal's to import, not the catalog's)",
                body.metadata_location
            ))
        })?;

    let metadata = table_metadata(&source)?;
    let now = state.now_ms();
    let row = TableRow {
        warehouse: warehouse.clone(),
        namespace: parts.clone(),
        name: body.name.clone(),
        metadata_location: body.metadata_location.clone(),
        metadata: source.metadata.clone(),
        version: source.version,
        created_ms: now,
        updated_ms: now,
    };
    state.store.put_table(&row)?;
    state.store.mirror().await?;

    Ok(LoadTableResult {
        metadata_location: Some(row.metadata_location),
        metadata: Arc::new(metadata),
        config: None,
        storage_credentials: None,
    })
}

async fn rename_table(req: Request) -> Response {
    match rename_table_inner(&req).await {
        Ok(()) => no_content(),
        Err(e) => error_response(&e),
    }
}

async fn rename_table_inner(req: &Request) -> CatalogResult<()> {
    let state = state(req);
    let warehouse = prefix(req)?;
    state.profile(&warehouse)?;
    let body: RenameTableRequest = body_json(req)?;
    let who = principal(req);
    let from_parts = body.source.namespace.clone().inner();
    let to_parts = body.destination.namespace.clone().inner();
    state.authz.require(
        who.as_ref(),
        &table_object(&encode_namespace(&from_parts), &body.source.name),
        relation::WRITE,
    )?;
    state.authz.require(
        who.as_ref(),
        &namespace_object(&encode_namespace(&to_parts)),
        relation::CREATE_TABLE,
    )?;
    table_row(state, &warehouse, &from_parts, &body.source.name)?;
    namespace_row(state, &warehouse, &to_parts)?;
    if state
        .store
        .table(&warehouse, &to_parts, &body.destination.name)
        .is_some()
    {
        return Err(CatalogError::TableAlreadyExists(ident(
            &to_parts,
            &body.destination.name,
        )));
    }
    state.store.rename_table(
        &warehouse,
        &from_parts,
        &body.source.name,
        &to_parts,
        &body.destination.name,
    )?;
    state.store.mirror().await?;
    Ok(())
}

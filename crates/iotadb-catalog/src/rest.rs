//! The Iceberg REST payload envelope.
//!
//! These are the wire documents of the Iceberg REST catalog spec as **lakekeeper** spells them,
//! transcribed from lakekeeper's pinned revision (`d1cffa24c7de33ea757e0bd03329689408236f82`,
//! `crates/iceberg-ext/src/catalog/rest/{catalog_config,namespace,table,error}.rs`) and from its
//! OpenAPI operation table (`crates/lakekeeper/src/api/endpoints.rs`). The routes themselves are
//! in [`crate::routes`]; the field-by-field proof that our bytes are those documents is
//! [`crate::conformance`].
//!
//! The **deep** half of the contract is not transcribed here — it is linked from the pinned
//! `iceberg` crate (lakekeeper's fork of iceberg-rust at `42cab5d673f796fd4888fd1fec1fc89dccfbb2db`):
//! `TableMetadata`/`TableMetadataRef`, `TableUpdate`, `TableRequirement`, `Schema`, `SortOrder`,
//! `UnboundPartitionSpec`, `NamespaceIdent`, `TableIdent`. Those are the types a table's metadata
//! document and a commit are made of, and they are the pinned dependency's own code, not ours.
//!
//! Why the envelope is transcribed rather than imported: lakekeeper's `iceberg-ext` carries a
//! `#[cfg(not(tracing_unstable))] compile_error!`, so it only builds with a workspace-wide
//! `RUSTFLAGS="--cfg tracing_unstable"`. That flag is not this crate's to set (it re-fingerprints
//! every crate in the workspace). The `pinned-contract` feature enables `iceberg-ext` and
//! `tests/pinned_contract.rs` cross-checks every envelope below against lakekeeper's own struct —
//! same JSON in, same JSON out, field by field. See the feature's note in `Cargo.toml`.

use std::collections::HashMap;
use std::sync::Arc;

use iceberg::spec::{Schema, SortOrder, TableMetadataRef, UnboundPartitionSpec};
use iceberg::{NamespaceIdent, TableIdent, TableRequirement, TableUpdate};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// `GET /v1/config` — `iceberg-ext`'s `catalog::rest::CatalogConfig`
/// (`crates/iceberg-ext/src/catalog/rest/catalog_config.rs`), `#[serde(rename_all = "kebab-case")]`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct CatalogConfig {
    /// Client configuration this server's answers override.
    pub overrides: HashMap<String, String>,
    /// Client configuration applied before the client's own.
    pub defaults: HashMap<String, String>,
    /// The Iceberg REST endpoints this catalog serves, as `METHOD /path` with the `/v1` base
    /// stripped — the same spelling lakekeeper reports.
    pub endpoints: Vec<String>,
    /// Window in which an `Idempotency-Key` is honoured, as an ISO-8601 duration. Absence means
    /// the server does not implement idempotency keys at all, so it is omitted, not sent as null.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key_lifetime: Option<String>,
}

/// `POST /v1/{prefix}/namespaces`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateNamespaceRequest {
    /// One or more levels of a namespace.
    pub namespace: NamespaceIdent,
    /// String-to-string namespace properties.
    pub properties: Option<HashMap<String, String>>,
}

/// `POST /v1/{prefix}/namespaces` → 200.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CreateNamespaceResponse {
    pub namespace: NamespaceIdent,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub properties: Option<HashMap<String, String>>,
}

/// `GET /v1/{prefix}/namespaces/{namespace}` → 200.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct GetNamespaceResponse {
    pub namespace: NamespaceIdent,
    /// Stable id of the namespace, returned only when asked for (`return-uuid`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace_uuid: Option<Uuid>,
    /// `None` when the server does not support namespace properties at all; `{}` when it does and
    /// none are set.
    pub properties: Option<Arc<HashMap<String, String>>>,
}

/// `POST /v1/{prefix}/namespaces/{namespace}/properties`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct UpdateNamespacePropertiesRequest {
    pub removals: Option<Vec<String>>,
    pub updates: Option<HashMap<String, String>>,
}

/// `POST /v1/{prefix}/namespaces/{namespace}/properties` → 200.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct UpdateNamespacePropertiesResponse {
    /// Keys added or updated.
    pub updated: Vec<String>,
    /// Keys removed.
    pub removed: Vec<String>,
    /// Keys asked to be removed that were not there — a partial success. Optional for servers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<Vec<String>>,
}

/// `GET /v1/{prefix}/namespaces` → 200.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ListNamespacesResponse {
    /// Pagination cursor; omitted (not null) at the end of the listing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
    pub namespaces: Arc<Vec<NamespaceIdent>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub namespace_uuids: Option<Vec<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protection_status: Option<Vec<bool>>,
}

/// `POST /v1/{prefix}/namespaces/{namespace}/tables`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct CreateTableRequest {
    pub name: String,
    pub location: Option<String>,
    pub schema: Schema,
    pub partition_spec: Option<UnboundPartitionSpec>,
    pub write_order: Option<SortOrder>,
    pub stage_create: Option<bool>,
    pub properties: Option<HashMap<String, String>>,
}

/// `POST /v1/{prefix}/namespaces/{namespace}/register`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct RegisterTableRequest {
    pub name: String,
    pub metadata_location: String,
    #[serde(default)]
    pub overwrite: bool,
}

/// `POST /v1/{prefix}/tables/rename`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct RenameTableRequest {
    pub source: TableIdent,
    pub destination: TableIdent,
}

/// `GET /v1/{prefix}/namespaces/{namespace}/tables` → 200.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct ListTablesResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_page_token: Option<String>,
    pub identifiers: Arc<Vec<TableIdent>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table_uuids: Option<Vec<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protection_status: Option<Vec<bool>>,
}

/// One vended credential set, scoped to `prefix`.
///
/// `prefix` is the storage location the credential is good for; the caller is expected to refuse
/// to use it anywhere else. The `config` map carries only what an object-store client needs to
/// *present* the credential — never the credential that grants the catalog its own access.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageCredential {
    pub prefix: String,
    pub config: HashMap<String, String>,
}

/// `GET …/tables/{table}/credentials` → 200.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct LoadCredentialsResponse {
    pub storage_credentials: Vec<StorageCredential>,
}

/// The `LoadTableResult` — the answer to both `POST …/tables` and `GET …/tables/{table}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct LoadTableResult {
    /// `null` when the table is staged as part of a transaction.
    pub metadata_location: Option<String>,
    pub metadata: TableMetadataRef,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_credentials: Option<Vec<StorageCredential>>,
}

/// `POST …/tables/{table}` — a commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct CommitTableRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub identifier: Option<TableIdent>,
    pub requirements: Vec<TableRequirement>,
    pub updates: Vec<TableUpdate>,
}

/// `POST …/tables/{table}` → 200.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct CommitTableResponse {
    pub metadata_location: String,
    pub metadata: TableMetadataRef,
    pub config: Option<HashMap<String, String>>,
}

/// The Iceberg error payload: every non-2xx body is one of these.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ErrorModel {
    /// Human-readable message.
    pub message: String,
    /// Internal type definition of the error (`NoSuchTableException`, `NotAuthorized`, …).
    #[serde(rename = "type")]
    pub r#type: String,
    /// The HTTP status code, repeated in the body.
    pub code: u16,
    /// A server-side stack, when the server chooses to disclose one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stack: Vec<String>,
}

/// The wrapper every error body is sent in.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct IcebergErrorResponse {
    pub error: ErrorModel,
}

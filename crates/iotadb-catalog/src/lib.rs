//! **iotadb-catalog — the Iceberg REST catalog, in Rust, on our four substrates.**
//!
//! We ship the Iceberg REST surface. This crate serves the routes lakekeeper serves, in the shapes
//! lakekeeper sends, with the decisions it makes — and binds them to iotadb instead of to
//! lakekeeper's own backends.
//!
//! # The four substrates
//!
//! | What | Bound to |
//! |---|---|
//! | the HTTP surface | **servelet** (`servelet-router` is the axum face: params, wildcards, `nest`, `merge`, `layer`) |
//! | the catalog's metadata | **iotadb's store** — namespaces and tables are `Lorelake` rows whose bodies are chunks; the `psql` face reads a mirror of them (`iotadb::resp::pg_serve` over `SharedSqlDb`) |
//! | authorization | **the edge face** — `iotadb::rel_store::DurableRel`, the same `check` the rest of iotadb answers with. No `authz-openfga`, and no second policy engine |
//! | object storage | **the storage profile and the lake's S3 loop** — the catalog computes each table's location from its profile, vends a table-scoped credential for it, and leaves publication to the seal. No `object_store` |
//!
//! # The contract
//!
//! Pinned, not re-invented:
//!
//! * lakekeeper `d1cffa24c7de33ea757e0bd03329689408236f82` — the route table, the payload
//!   documents, the error envelope, the credential-vending model, the audit shape.
//! * lakekeeper's fork of iceberg-rust `42cab5d673f796fd4888fd1fec1fc89dccfbb2db` — `TableMetadata`,
//!   `TableUpdate`, `TableRequirement`, `Schema`, `SortOrder`, `NamespaceIdent`, `TableIdent`.
//!   These are dependencies, not vendored source.
//!
//! [`conformance`] is what keeps us compatible: one request/response fixture pair per route,
//! compared **field by field** against what the server answers, with the pinned crate re-reading
//! the deep documents. A prose description of the contract is not evidence; a comparison is.
//!
//! # Getting a catalog
//!
//! ```
//! use iotadb_catalog::{catalog_router, CatalogSettings, CatalogState};
//! use iotadb_catalog::creds::{StorageProfile, StoreCredential, VendingService};
//!
//! let profile = StorageProfile::new(
//!     "default", "warehouse", "lake", "minio.internal", 9000, "us-east-1", true,
//!     StoreCredential::new("catalog-access-key", "catalog-secret-key"),
//! );
//! let settings = CatalogSettings::new("wh", "default", VendingService::new([profile], Some(3600)))
//!     .expect("the profile is configured");
//! let state = CatalogState::in_memory(settings).expect("the store opens");
//! let router = catalog_router(state);  // GET /v1/config, /v1/{prefix}/namespaces, …
//! ```
//!
//! Requests are authorized against the same [`CatalogState::authz`] edge face the routes use:
//!
//! ```
//! # use iotadb_catalog::{CatalogSettings, CatalogState};
//! # use iotadb_catalog::creds::{StorageProfile, StoreCredential, VendingService};
//! # let profile = StorageProfile::new("default", "warehouse", "lake", "minio", 9000, "us-east-1", true, StoreCredential::new("k", "s"));
//! # let settings = CatalogSettings::new("wh", "default", VendingService::new([profile], None)).unwrap();
//! # let state = CatalogState::in_memory(settings).unwrap();
//! state.authz().grant("warehouse:wh", "list_namespaces", "user:ann").unwrap();
//! assert!(state.authz().check("warehouse:wh", "list_namespaces", "user:ann"));
//! ```

#![forbid(unsafe_code)]
#![warn(missing_debug_implementations, rust_2018_idioms)]

pub mod authz;
pub mod clock;
pub mod conformance;
pub mod creds;
pub mod error;
pub mod ident;
pub mod rest;
pub mod routes;
pub mod store;

pub use authz::{namespace_object, relation, table_object, warehouse_object, EdgeAuthz, Principal};
pub use clock::{Clock, FixedClock, SystemClock};
pub use creds::{StorageProfile, StoreCredential, VendedCredential, VendingService};
pub use error::{CatalogError, CatalogResult};
pub use rest::{
    CommitTableRequest, CommitTableResponse, CreateNamespaceRequest, CreateNamespaceResponse,
    CreateTableRequest, ErrorModel, GetNamespaceResponse, IcebergErrorResponse,
    ListNamespacesResponse, ListTablesResponse, LoadCredentialsResponse, LoadTableResult,
    RegisterTableRequest, RenameTableRequest, UpdateNamespacePropertiesRequest,
    UpdateNamespacePropertiesResponse,
};
pub use routes::{catalog_router, CatalogSettings, CatalogState, BASE_PATH};
pub use store::{CatalogStore, CredentialRow, NamespaceRow, TableRow, WarehouseRow};

/// The pinned lakekeeper revision the contract is transcribed from.
pub const PIN_LAKEKEEPER: &str = conformance::PIN_LAKEKEEPER;
/// The pinned iceberg-rust revision (lakekeeper's fork) this crate links.
pub const PIN_ICEBERG: &str = conformance::PIN_ICEBERG;

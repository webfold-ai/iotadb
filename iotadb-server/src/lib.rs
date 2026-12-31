//! The pieces of `iotadb-server` that are libraries: the `/geo/*` face and the `/plan/v1/*`
//! planner API. `main.rs` wires them to the listeners.

pub mod blob_http;
pub mod corpus_explorer;
pub mod corpus_transform;
pub mod drain;
pub mod face_auth;
pub mod geo;
pub mod hub_api;
pub mod hub_lfs;
pub mod key_admin;
pub mod lake_api;
pub mod node_role;
pub mod ontology_api;
pub mod operations;
pub mod plan_api;
pub mod review_api;
/// The server's TLS configuration: the certificate and key the remote faces are served with.
pub mod tls;

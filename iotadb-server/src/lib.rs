//! The pieces of `iotadb-server` that are libraries: the `/geo/*` face and the `/plan/v1/*`
//! planner API. `main.rs` wires them to the listeners.

pub mod face_auth;
pub mod key_admin;
pub mod operations;
pub mod drain;
pub mod blob_http;
pub mod geo;
pub mod lake_api;
pub mod corpus_explorer;
pub mod corpus_transform;
pub mod ontology_api;
pub mod node_role;
pub mod plan_api;
/// The server's TLS configuration: the certificate and key the remote faces are served with.
pub mod tls;

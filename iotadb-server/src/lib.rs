//! The pieces of `iotadb-server` that are libraries: the `/geo/*` face and the `/plan/v1/*`
//! planner API. `main.rs` wires them to the listeners.

pub mod face_auth;
pub mod geo;
pub mod lake_api;
pub mod plan_api;

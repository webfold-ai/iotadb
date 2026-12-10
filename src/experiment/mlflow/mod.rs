//! MLflow's tracking protocol, answered by the experiment record.
//!
//! MLflow's tracking API is the protocol every lifecycle tool speaks (Aim, Comet, W&B's
//! importers, MLflow's own UI and client). This module makes iotadb answer it in Rust:
//!
//! - [`protocol`] is the wire documents, transcribed from MLflow 2.x;
//! - [`service`] maps them onto [`crate::experiment`]'s record kinds and serves the router;
//! - [`fingerprint`] is the one identity derivation both this face and the file-store adapter use.
//!
//! The endpoint table, the record mapping and what is lossy are in `docs/experiment/mlflow.md`.
//!
//! ## What is not here
//!
//! The **model registry** (`registered-models/*`, `model-versions/*`) is deliberately out of
//! scope: a registered model is not a run, it is a named, versioned artifact lineage that belongs
//! to freighter and is keyed by the same fingerprint. It is the named follow-up, not a silently
//! missing route: the fallback answers `ENDPOINT_NOT_FOUND` and the document says why.

pub mod fingerprint;
pub mod protocol;
pub mod service;

pub use fingerprint::derive as derive_fingerprint;
pub use protocol::API_BASE;
pub use service::{
    mlflow_router, parse_multipart, principal, run_key, run_stream, MlflowAuth, MlflowError, MlflowResult,
    MlflowService, MlflowState, Part,
};

#[cfg(test)]
mod tests;

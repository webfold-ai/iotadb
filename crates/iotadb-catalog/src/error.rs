//! The catalog's own error type and its translation to the Iceberg error payload.
//!
//! Every non-2xx answer the catalog produces is an [`IcebergErrorResponse`]: the Iceberg REST
//! spec's error envelope, whose field set and `type` vocabulary lakekeeper's pinned revision
//! spells out in `crates/iceberg-ext/src/catalog/rest/error.rs` and
//! `crates/lakekeeper/src/service/catalog_store/*.rs`. The `type` strings below are the ones that
//! pinned revision sends for the same conditions, so a client that branches on `type` (the
//! Iceberg Java/Python clients do) branches the same way against this catalog.

use crate::rest::{ErrorModel, IcebergErrorResponse};

/// A catalog failure, already classified the way the REST surface has to answer it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CatalogError {
    /// The `{prefix}` segment is not a warehouse this catalog serves.
    #[error("warehouse {0} not found")]
    NoSuchWarehouse(String),
    /// The namespace does not exist.
    #[error("namespace {0} not found")]
    NoSuchNamespace(String),
    /// The namespace already exists.
    #[error("namespace {0} already exists")]
    NamespaceAlreadyExists(String),
    /// A namespace can only be dropped when it is empty.
    #[error("namespace {0} is not empty")]
    NamespaceNotEmpty(String),
    /// The table does not exist.
    #[error("table {0} not found")]
    NoSuchTable(String),
    /// The table already exists.
    #[error("table {0} already exists")]
    TableAlreadyExists(String),
    /// The commit's requirements did not hold against the stored metadata.
    #[error("commit failed: {0}")]
    CommitFailed(String),
    /// The caller is authenticated but the edge face does not grant the relation.
    ///
    /// The three fields are carried, not just the message, because the denial *is* the
    /// `(object, relation, subject)` triple the relation face evaluated — a caller that cannot
    /// see which relation it is missing cannot fix its grant.
    #[error("not authorized: `{subject}` has no `{relation}` on `{object}`")]
    NotAuthorized {
        object: String,
        relation: String,
        subject: String,
    },
    /// No principal was presented at all.
    #[error("no authenticated principal: {0}")]
    Unauthenticated(String),
    /// The request could not be understood.
    #[error("bad request: {0}")]
    BadRequest(String),
    /// Anything the catalog could not do for a reason of its own.
    #[error("internal error: {0}")]
    Internal(String),
}

impl CatalogError {
    /// The HTTP status this error is answered with.
    #[must_use]
    pub fn status(&self) -> u16 {
        match self {
            Self::NoSuchWarehouse(_) | Self::NoSuchNamespace(_) | Self::NoSuchTable(_) => 404,
            Self::NamespaceAlreadyExists(_) | Self::TableAlreadyExists(_) => 409,
            Self::NamespaceNotEmpty(_) => 409,
            Self::CommitFailed(_) => 409,
            Self::NotAuthorized { .. } => 403,
            Self::Unauthenticated(_) => 401,
            Self::BadRequest(_) => 400,
            Self::Internal(_) => 500,
        }
    }

    /// The `type` the pinned revision uses for the same condition.
    #[must_use]
    pub fn error_type(&self) -> &'static str {
        match self {
            Self::NoSuchWarehouse(_) => "NoSuchWarehouseException",
            Self::NoSuchNamespace(_) => "NoSuchNamespaceException",
            Self::NamespaceAlreadyExists(_) => "AlreadyExistsException",
            Self::NamespaceNotEmpty(_) => "NamespaceNotEmptyException",
            Self::NoSuchTable(_) => "NoSuchTableException",
            Self::TableAlreadyExists(_) => "AlreadyExistsException",
            Self::CommitFailed(_) => "CommitFailedException",
            Self::NotAuthorized { .. } => "NotAuthorized",
            Self::Unauthenticated(_) => "Unauthorized",
            Self::BadRequest(_) => "BadRequestException",
            Self::Internal(_) => "InternalServerError",
        }
    }

    /// The message this error is answered with. For a denial it names the missing relation.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::NotAuthorized {
                object,
                relation,
                subject,
            } => format!(
                "permission denied: subject `{subject}` is missing relation `{relation}` on \
                 `{object}` (checked by the iotadb edge face)"
            ),
            other => other.to_string(),
        }
    }

    /// The wire body.
    #[must_use]
    pub fn to_response(&self) -> IcebergErrorResponse {
        IcebergErrorResponse {
            error: ErrorModel {
                message: self.message(),
                r#type: self.error_type().to_string(),
                code: self.status(),
                stack: Vec::new(),
            },
        }
    }
}

impl From<iceberg::Error> for CatalogError {
    fn from(e: iceberg::Error) -> Self {
        // The pinned `iceberg` crate classifies its own failures; a rejected commit and an
        // unreadable metadata document both have to reach the client as something it can act on.
        match e.kind() {
            iceberg::ErrorKind::CatalogCommitConflicts => Self::CommitFailed(e.to_string()),
            iceberg::ErrorKind::DataInvalid => Self::BadRequest(e.to_string()),
            _ => Self::Internal(e.to_string()),
        }
    }
}

impl From<std::io::Error> for CatalogError {
    fn from(e: std::io::Error) -> Self {
        match e.kind() {
            std::io::ErrorKind::InvalidInput => Self::BadRequest(e.to_string()),
            _ => Self::Internal(e.to_string()),
        }
    }
}

impl From<serde_json::Error> for CatalogError {
    fn from(e: serde_json::Error) -> Self {
        Self::BadRequest(format!("malformed JSON: {e}"))
    }
}

/// Convenience alias for the catalog's fallible operations.
pub type CatalogResult<T> = Result<T, CatalogError>;

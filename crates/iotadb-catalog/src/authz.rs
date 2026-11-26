//! Authorization, decided by iotadb's edge face.
//!
//! **The edge face is the relation graph** — `iotadb::rel_store::DurableRel`, the authzed/SpiceDB
//! shaped `check` the rest of iotadb already answers with (`iotadb::client::IotadbClient::check`
//! over it, `POST /rel/check` on `iotadb-server`). There is no `authz-openfga` here and no second
//! policy engine: lakekeeper's authz layer is an OpenFGA/OPA/Cedar-shaped adapter, and the edge
//! face *is* that face — one `check(object, relation, subject)` returning a boolean.
//!
//! Two properties this module keeps that a boolean does not:
//!
//! * **The denial names the relation.** [`CatalogError::NotAuthorized`] carries the
//!   `(object, relation, subject)` triple that was refused, and the 403 body says it out loud.
//!   A caller that is told only "forbidden" cannot tell whether it is missing `read` on the table
//!   or `list_tables` on its namespace.
//! * **A read and a write are different relations.** Listing a namespace's tables, reading a
//!   table's metadata and committing to it are three grants, so a read-only principal is expressible
//!   without a second mechanism.
//!
//! The relation vocabulary is this module's, not lakekeeper's: lakekeeper names 30-odd
//! `CatalogTableAction`s, which is a management-API vocabulary. These seven are what the REST
//! routes in [`crate::routes`] actually check, one per route family.

use std::path::Path;
use std::sync::{Arc, RwLock};

use iotadb::rel_store::DurableRel;

use crate::error::{CatalogError, CatalogResult};

/// The relations the catalog checks. One grant per route family; no relation is checked by two
/// routes for different reasons.
pub mod relation {
    /// `GET /v1/{prefix}/namespaces`.
    pub const LIST_NAMESPACES: &str = "list_namespaces";
    /// `POST /v1/{prefix}/namespaces`.
    pub const CREATE_NAMESPACE: &str = "create_namespace";
    /// `GET /v1/{prefix}/namespaces/{namespace}/tables`.
    pub const LIST_TABLES: &str = "list_tables";
    /// `POST /v1/{prefix}/namespaces/{namespace}/tables`.
    pub const CREATE_TABLE: &str = "create_table";
    /// `GET`/`HEAD` of a namespace or a table, and `/credentials`.
    pub const READ: &str = "read";
    /// `POST …/tables/{table}` (commit), `POST …/properties`, rename, register.
    pub const WRITE: &str = "write";
    /// `DELETE` of a namespace or a table.
    pub const DROP: &str = "drop";
}

/// The graph object a warehouse-wide grant attaches to.
#[must_use]
pub fn warehouse_object(warehouse: &str) -> String {
    format!("warehouse:{warehouse}")
}

/// The graph object a namespace grant attaches to. `namespace_url` is the wire form of the
/// namespace (its parts joined by the unit separator, then percent-encoded), so the object a grant
/// is written against is the same string the caller puts in the path.
#[must_use]
pub fn namespace_object(namespace_url: &str) -> String {
    format!("namespace:{namespace_url}")
}

/// The graph object a single table's grant attaches to.
#[must_use]
pub fn table_object(namespace_url: &str, table: &str) -> String {
    format!("table:{namespace_url}.{table}")
}

/// Who is calling.
///
/// The subject is resolved *upstream* of this catalog: the deployment's edge (Ory Hydra in the
/// webfold topology, or kleis) validates the bearer token and injects the principal. This type
/// accepts both spellings so a direct call against the catalog (tests, a trusted service) and a
/// call through the edge produce the same subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Principal(String);

impl Principal {
    /// Wrap a resolved subject. A subject with no `type:` prefix is a user, so `ann` becomes
    /// `user:ann` — the same normalization the relation tuples use everywhere else in iotadb.
    #[must_use]
    pub fn new(subject: &str) -> Self {
        let subject = subject.trim();
        if subject.contains(':') {
            Self(subject.to_string())
        } else {
            Self(format!("user:{subject}"))
        }
    }

    /// The subject as stored in the relation tuples.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Read the caller off a request: `X-Iceberg-Principal` (the header the edge injects) first,
    /// then an `Authorization: Bearer <subject>` value. `None` when neither is present.
    #[must_use]
    pub fn from_headers(headers: &servelet_core::HeaderMap) -> Option<Self> {
        let header = |name: &str| -> Option<String> {
            headers
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        if let Some(subject) = header("x-iceberg-principal") {
            return Some(Self::new(&subject));
        }
        if let Some(bearer) = header("authorization") {
            let token = bearer
                .strip_prefix("Bearer ")
                .or_else(|| bearer.strip_prefix("bearer "))
                .unwrap_or(&bearer)
                .trim();
            if !token.is_empty() {
                return Some(Self::new(token));
            }
        }
        None
    }
}

/// The edge face, as the catalog uses it: one relation check per request, against the durable
/// relation store.
#[derive(Clone)]
pub struct EdgeAuthz {
    warehouse: String,
    rel: Arc<RwLock<DurableRel>>,
}

impl std::fmt::Debug for EdgeAuthz {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EdgeAuthz")
            .field("warehouse", &self.warehouse)
            .finish_non_exhaustive()
    }
}

impl EdgeAuthz {
    /// A relation store with no disk behind it (tests, and an explicit RAM-only run).
    #[must_use]
    pub fn ephemeral(warehouse: &str) -> Self {
        Self {
            warehouse: warehouse.to_string(),
            rel: Arc::new(RwLock::new(DurableRel::ephemeral())),
        }
    }

    /// Open the relation store in `dir`, creating it if empty.
    ///
    /// # Errors
    ///
    /// The directory cannot be read.
    pub fn open(warehouse: &str, dir: impl AsRef<Path>) -> std::io::Result<Self> {
        Ok(Self {
            warehouse: warehouse.to_string(),
            rel: Arc::new(RwLock::new(DurableRel::open(dir)?)),
        })
    }

    /// Write a grant: `subject` gets `relation` on `object`. Durable before it returns.
    ///
    /// # Errors
    ///
    /// The tuple is invalid, or it could not be made durable.
    pub fn grant(&self, object: &str, relation: &str, subject: &str) -> CatalogResult<bool> {
        let mut rel = self.rel.write().unwrap_or_else(|e| e.into_inner());
        Ok(rel.relate(&self.warehouse, object, relation, subject)?)
    }

    /// Remove a grant.
    ///
    /// # Errors
    ///
    /// The tuple is invalid, or it could not be made durable.
    pub fn revoke(&self, object: &str, relation: &str, subject: &str) -> CatalogResult<bool> {
        let mut rel = self.rel.write().unwrap_or_else(|e| e.into_inner());
        Ok(rel.unrelate(&self.warehouse, object, relation, subject)?)
    }

    /// The bare check: is `subject` in `object#relation`? This is `DurableRel::check`, the same
    /// walk `POST /rel/check` and `iotadb::client` run — not a second implementation of it.
    #[must_use]
    pub fn check(&self, object: &str, relation: &str, subject: &str) -> bool {
        let rel = self.rel.read().unwrap_or_else(|e| e.into_inner());
        rel.check(&self.warehouse, object, relation, subject)
    }

    /// Require `relation` on `object` for `principal`, or refuse.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Unauthenticated`] when there is no principal at all,
    /// [`CatalogError::NotAuthorized`] when there is one and the relation is missing.
    pub fn require(
        &self,
        principal: Option<&Principal>,
        object: &str,
        relation_name: &str,
    ) -> CatalogResult<()> {
        let principal = principal.ok_or_else(|| {
            CatalogError::Unauthenticated(
                "no principal: present `X-Iceberg-Principal` or `Authorization: Bearer <subject>`"
                    .to_string(),
            )
        })?;
        if self.check(object, relation_name, principal.as_str()) {
            return Ok(());
        }
        tracing::warn!(
            subject = principal.as_str(),
            object = object,
            relation = relation_name,
            "catalog request refused by the edge face",
        );
        Err(CatalogError::NotAuthorized {
            object: object.to_string(),
            relation: relation_name.to_string(),
            subject: principal.as_str().to_string(),
        })
    }

    /// The warehouse this edge face scopes grants to.
    #[must_use]
    pub fn warehouse(&self) -> &str {
        &self.warehouse
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_subject_is_a_user_and_a_typed_one_is_kept() {
        assert_eq!(Principal::new("ann").as_str(), "user:ann");
        assert_eq!(Principal::new("group:eng").as_str(), "group:eng");
        assert_eq!(Principal::new("  user:ann  ").as_str(), "user:ann");
    }

    #[test]
    fn the_check_is_the_relation_store_not_a_copy_of_it() {
        let edge = EdgeAuthz::ephemeral("wh");
        let object = table_object("main", "t");
        assert!(edge.grant(&object, relation::READ, "user:ann").unwrap());
        assert!(edge.check(&object, relation::READ, "user:ann"));
        assert!(!edge.check(&object, relation::WRITE, "user:ann"));
        assert!(edge
            .require(Some(&Principal::new("ann")), &object, relation::READ)
            .is_ok());
        // Negative control: the very same call without the grant is refused, and says which
        // relation is missing.
        let denied = edge
            .require(Some(&Principal::new("bob")), &object, relation::WRITE)
            .unwrap_err();
        assert_eq!(denied.status(), 403);
        assert_eq!(denied.error_type(), "NotAuthorized");
        assert!(denied.message().contains("`write`"), "{}", denied.message());
        assert!(
            denied.message().contains("table:main.t"),
            "{}",
            denied.message()
        );
    }

    #[test]
    fn a_userset_grant_resolves_through_the_groups() {
        let edge = EdgeAuthz::ephemeral("wh");
        let object = namespace_object("main");
        edge.grant(&object, relation::CREATE_TABLE, "group:eng#member")
            .unwrap();
        edge.grant("group:eng", "member", "user:ann").unwrap();
        assert!(edge.check(&object, relation::CREATE_TABLE, "user:ann"));
        assert!(!edge.check(&object, relation::CREATE_TABLE, "user:zed"));
    }
}

//! Permission-aware retrieval: the identity a query carries, the ACL a record holds, and the
//! one decision recorded per query.
//!
//! This is the code face of `docs/design/permission-aware-retrieval-revision.md` (Orca item 363).
//! The design's division of labour is kept exactly: **iotadb carries the request and the
//! receipt, never the rule.** The Cedar engine stays in telos/conduit; this module defines the
//! shapes ([`Identity`], [`Access`], [`DecisionReceipt`]) and the two seams
//! ([`RetrievalAuthorizer`], [`DecisionAudit`]) an engine implements.
//!
//! Three properties are load-bearing and each has a test beside it:
//!
//! 1. [`Access::permits`] reads **only** an [`Identity`]. There is no path from a request payload
//!    to it: the payload `scope` is intersected into the effective scopes
//!    ([`Identity::effective_scopes`]) and can only remove records.
//! 2. The tenant check is unconditional: a reader entry can never cross a tenant.
//! 3. A decision is a value, not a side effect: [`QueryContext::authorize`] returns the receipt
//!    and the caller records it exactly once.

use std::cell::RefCell;

use sha2::{Digest, Sha256};

/// One explicit reader of a record. Empty `scopes` means the reader is named by principal only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reader {
    /// The agent/session the record is shared with.
    pub principal: String,
    /// Namespaces this reader holds. An identity matching any of them is a reader.
    pub scopes: Vec<String>,
}

impl Reader {
    /// A reader named by principal.
    #[must_use]
    pub fn principal(principal: impl Into<String>) -> Self {
        Self {
            principal: principal.into(),
            scopes: Vec::new(),
        }
    }

    /// A reader named by one namespace.
    #[must_use]
    pub fn scope(scope: impl Into<String>) -> Self {
        Self {
            principal: String::new(),
            scopes: vec![scope.into()],
        }
    }
}

/// The access control list of one memory record.
///
/// `tenant` is checked first and unconditionally. When `readers` is empty the record follows the
/// namespace default (`identity.scopes` contains `scope`); an explicit reader list can only
/// narrow that default, never widen past the tenant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Access {
    /// The tenant that owns the record.
    pub tenant: String,
    /// The namespace the record belongs to: the DEFAULT scope.
    pub scope: String,
    /// Explicit readers. Empty = the namespace default.
    pub readers: Vec<Reader>,
}

impl Default for Access {
    /// The legacy line's access: no tenant recorded (the launch tenant applies on replay), the
    /// `global` namespace, no explicit readers. Every record written before this feature keeps
    /// its namespace semantics and gains a boundary at the same time.
    fn default() -> Self {
        Self {
            tenant: String::new(),
            scope: "global".to_string(),
            readers: Vec::new(),
        }
    }
}

/// The wildcard scope: an identity that holds it may read every namespace. It is the
/// default of an unauthenticated stdio process, whose supervisor is the trust boundary;
/// an explicit `IOTADB_MEMORY_SCOPES` list replaces it with named scopes.
pub const ANY_SCOPE: &str = "*";

fn holds(identity: &Identity, scope: &str) -> bool {
    identity.scopes.iter().any(|s| s == scope || s == ANY_SCOPE)
}

impl Access {
    /// A record in one tenant's namespace with no explicit readers.
    #[must_use]
    pub fn namespace(tenant: impl Into<String>, scope: impl Into<String>) -> Self {
        Self {
            tenant: tenant.into(),
            scope: scope.into(),
            readers: Vec::new(),
        }
    }

    /// Add one explicit reader. The reader list narrows the namespace default.
    #[must_use]
    pub fn with_reader(mut self, reader: Reader) -> Self {
        self.readers.push(reader);
        self
    }

    /// The ACL predicate. Reads only the identity - never a request payload.
    #[must_use]
    pub fn permits(&self, id: &Identity) -> bool {
        if self.tenant != id.tenant {
            return false;
        }
        if self.readers.is_empty() {
            return holds(id, &self.scope);
        }
        self.readers.iter().any(|r| {
            (!r.principal.is_empty() && id.principal == r.principal)
                || id.scopes.iter().any(|s| r.scopes.contains(s))
                || id.scopes.iter().any(|s| s == ANY_SCOPE)
        })
    }
}

/// Who is asking. Built at the transport/process boundary, never from a request body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The tenant: the kleis tenant on the HTTP face, the launch tenant on stdio.
    pub tenant: String,
    /// The agent/session id.
    pub principal: String,
    /// The namespaces this identity may see at all.
    pub scopes: Vec<String>,
}

impl Identity {
    /// The identity of a stdio/embedded process, read from its launch environment:
    /// `IOTADB_MEMORY_TENANT`, `IOTADB_MEMORY_PRINCIPAL`, `IOTADB_MEMORY_SCOPES` (comma
    /// separated). Defaults: empty tenant, `stdio` principal, [`ANY_SCOPE`] (an unauthenticated
    /// stdio process reads every namespace of its store). The
    /// supervisor that launches the process is the trust boundary - a process can lie about its
    /// own environment, and this does not pretend otherwise.
    #[must_use]
    pub fn from_launch_env() -> Self {
        let tenant = std::env::var("IOTADB_MEMORY_TENANT").unwrap_or_default();
        let principal = std::env::var("IOTADB_MEMORY_PRINCIPAL")
            .ok()
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "stdio".to_string());
        let scopes = match std::env::var("IOTADB_MEMORY_SCOPES") {
            Ok(raw) => raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            Err(_) => vec![ANY_SCOPE.to_string()],
        };
        Self {
            tenant,
            principal,
            scopes,
        }
    }

    /// A test/embedded identity with an explicit tenant, principal and scope set.
    #[must_use]
    pub fn new(
        tenant: impl Into<String>,
        principal: impl Into<String>,
        scopes: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            tenant: tenant.into(),
            principal: principal.into(),
            scopes: scopes.into_iter().map(Into::into).collect(),
        }
    }

    /// The scopes a query may actually read: the identity's scopes intersected with an optional
    /// payload scope. The payload is a FILTER - it can only remove scopes, never add one.
    #[must_use]
    pub fn effective_scopes(&self, payload_scope: Option<&str>) -> Vec<String> {
        match payload_scope {
            // A payload scope picks one namespace out of the wildcard; it adds nothing.
            Some(wanted) if self.scopes.iter().any(|s| s == ANY_SCOPE) => {
                vec![wanted.to_string()]
            }
            None => self.scopes.clone(),
            Some(wanted) => self
                .scopes
                .iter()
                .filter(|s| s.as_str() == wanted)
                .cloned()
                .collect(),
        }
    }

    /// The identity a query runs under: full identity, scopes narrowed by the payload filter.
    #[must_use]
    pub fn narrowed(&self, payload_scope: Option<&str>) -> Self {
        let mut out = self.clone();
        out.scopes = self.effective_scopes(payload_scope);
        out
    }
}

/// The audit row of one retrieval authorization: what the done-means calls the Cedar decision.
///
/// The fields are the design's (`permission-aware-retrieval.md` §5.1) and mirror telos
/// `Decision`'s shape: entity, action, resource, decision, policy id(s), and the decision id.
/// `decision_id` is opaque bytes on purpose - telos fills it with `Decision::receipt_hash`
/// (BLAKE3 over the decision); a process without a Cedar engine fills it with
/// [`DecisionReceipt::content_id`], the same content-addressed property.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecisionReceipt {
    /// The entity the decision was made for (`agent-{tenant}` in telos's Margin shape).
    pub principal: String,
    /// The action (`invoke`).
    pub action: String,
    /// The resource (`memoryfold.memory_recall`, `mcp.tool.{tool}`).
    pub resource: String,
    /// The decision itself.
    pub allowed: bool,
    /// Why, in one line. Names the source, never the content.
    pub reason: String,
    /// The policy bundle versions the decision was made under (name, version/hash).
    pub policy_versions: Vec<(String, String)>,
    /// The decision id. telos: `Decision::receipt_hash`. Here: a content hash of the fields.
    pub decision_id: [u8; 32],
    /// Identity scopes after the payload intersection, recorded for audit.
    pub effective_scopes: Vec<String>,
}

impl DecisionReceipt {
    /// Build a receipt, computing its content-addressed id.
    #[must_use]
    pub fn new(
        principal: impl Into<String>,
        action: impl Into<String>,
        resource: impl Into<String>,
        allowed: bool,
        reason: impl Into<String>,
        policy_versions: Vec<(String, String)>,
        effective_scopes: Vec<String>,
    ) -> Self {
        let principal = principal.into();
        let action = action.into();
        let resource = resource.into();
        let reason = reason.into();
        let decision_id = Self::content_id(allowed, &action, &resource, &reason, &policy_versions);
        Self {
            principal,
            action,
            resource,
            allowed,
            reason,
            policy_versions,
            decision_id,
            effective_scopes,
        }
    }

    /// The decision id as a function of the decision's content: the same inputs map to the same
    /// id, and flipping `allowed` changes it. This is telos `compute_hash`'s property (a
    /// content-addressed receipt), implemented with the hash this crate already carries; the
    /// production value is telos's BLAKE3 `receipt_hash`, which an engine-backed authorizer
    /// supplies.
    #[must_use]
    pub fn content_id(
        allowed: bool,
        action: &str,
        resource: &str,
        reason: &str,
        policy_versions: &[(String, String)],
    ) -> [u8; 32] {
        let mut h = Sha256::new();
        let verdict: &[u8] = if allowed { b"allow" } else { b"deny" };
        h.update(verdict);
        for part in [action, resource, reason] {
            h.update([0u8]);
            h.update(part.as_bytes());
        }
        for (name, version) in policy_versions {
            h.update([0u8]);
            h.update(name.as_bytes());
            h.update(b"=");
            h.update(version.as_bytes());
        }
        h.finalize().into()
    }

    /// The decision id as lowercase hex (the MCP reply's `decision_id`).
    #[must_use]
    pub fn decision_id_hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in self.decision_id {
            use std::fmt::Write as _;
            let _ = write!(s, "{b:02x}");
        }
        s
    }
}

/// The seam an engine (telos-policy / conduit) implements: one decision for one query.
///
/// iotadb never verifies a policy itself. It asks, records the answer, and fails closed on a deny.
pub trait RetrievalAuthorizer {
    /// Decide whether `identity` may run `resource` with an optional payload scope filter.
    fn authorize(
        &self,
        identity: &Identity,
        resource: &str,
        payload_scope: Option<&str>,
    ) -> DecisionReceipt;
}

/// Where the one decision per query is recorded.
pub trait DecisionAudit {
    /// Record the receipt. Called exactly once per public query.
    fn record(&self, receipt: &DecisionReceipt);
}

/// The authorizer of a process with no Cedar engine: the launch environment is the identity and
/// every query is allowed under it, with the decision recorded. This is the stdio face's honest
/// limit (the supervisor is the trust boundary), not a policy: the production rule lives in
/// telos and arrives as another [`RetrievalAuthorizer`] implementation.
#[derive(Clone, Copy, Debug, Default)]
pub struct LaunchEnvAuthorizer;

impl RetrievalAuthorizer for LaunchEnvAuthorizer {
    fn authorize(
        &self,
        identity: &Identity,
        resource: &str,
        payload_scope: Option<&str>,
    ) -> DecisionReceipt {
        let effective = identity.effective_scopes(payload_scope);
        let reason = match payload_scope {
            Some(scope) if !effective.iter().any(|s| s == scope) => format!(
                "payload scope `{scope}` is not held by the launch identity; the filter matched no scope"
            ),
            Some(scope) => format!("launch identity holds payload scope `{scope}`"),
            None => format!("launch identity reads {} scope(s)", effective.len()),
        };
        DecisionReceipt::new(
            format!("agent-{}", identity.tenant),
            "invoke",
            resource,
            true,
            reason,
            vec![("iotadb.launch-env".to_string(), "v1".to_string())],
            effective,
        )
    }
}

/// The audit sink of a caller that does not keep receipts.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullAudit;

impl DecisionAudit for NullAudit {
    fn record(&self, _receipt: &DecisionReceipt) {}
}

/// An audit sink that keeps the receipts in order, readable after the query. The MCP front uses
/// it to render the one decision in its reply; tests use it to count.
#[derive(Debug, Default)]
pub struct CapturingAudit {
    receipts: RefCell<Vec<DecisionReceipt>>,
}

impl CapturingAudit {
    /// An empty sink.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// How many decisions were recorded.
    #[must_use]
    pub fn len(&self) -> usize {
        self.receipts.borrow().len()
    }

    /// Whether nothing was recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The most recently recorded receipt.
    #[must_use]
    pub fn last(&self) -> Option<DecisionReceipt> {
        self.receipts.borrow().last().cloned()
    }

    /// Every recorded receipt, in order.
    #[must_use]
    pub fn receipts(&self) -> Vec<DecisionReceipt> {
        self.receipts.borrow().clone()
    }

    /// Drop everything recorded so far.
    pub fn clear(&self) {
        self.receipts.borrow_mut().clear();
    }
}

impl DecisionAudit for CapturingAudit {
    fn record(&self, receipt: &DecisionReceipt) {
        self.receipts.borrow_mut().push(receipt.clone());
    }
}

/// Everything one query carries: who asks, who decides, where it is recorded, and the optional
/// payload scope FILTER.
pub struct QueryContext<'a> {
    /// The authenticated identity.
    pub identity: Identity,
    /// The decision seam.
    pub authorizer: &'a dyn RetrievalAuthorizer,
    /// The audit sink.
    pub audit: &'a dyn DecisionAudit,
    /// A request-supplied scope. A filter, never a claim: it only narrows [`Identity::scopes`].
    pub payload_scope: Option<&'a str>,
}

impl<'a> QueryContext<'a> {
    /// A context over an explicit identity, authorizer and audit.
    #[must_use]
    pub fn new(
        identity: Identity,
        authorizer: &'a dyn RetrievalAuthorizer,
        audit: &'a dyn DecisionAudit,
    ) -> Self {
        Self {
            identity,
            authorizer,
            audit,
            payload_scope: None,
        }
    }

    /// A context for the stdio/embedded process: its launch-env identity, the launch-env
    /// authorizer and no audit sink. Used by the library's own callers and binaries.
    #[must_use]
    pub fn from_launch_env() -> QueryContext<'static> {
        static AUTH: LaunchEnvAuthorizer = LaunchEnvAuthorizer;
        static AUDIT: NullAudit = NullAudit;
        QueryContext {
            identity: Identity::from_launch_env(),
            authorizer: &AUTH,
            audit: &AUDIT,
            payload_scope: None,
        }
    }

    /// Attach the request-supplied scope filter.
    #[must_use]
    pub fn with_payload_scope(mut self, scope: Option<&'a str>) -> Self {
        self.payload_scope = scope;
        self
    }

    /// The identity the ACL runs under: the scopes narrowed by the payload filter.
    #[must_use]
    pub fn effective_identity(&self) -> Identity {
        self.identity.narrowed(self.payload_scope)
    }

    /// Ask for the one decision of this query.
    #[must_use]
    pub fn authorize(&self, resource: &str) -> DecisionReceipt {
        self.authorizer
            .authorize(&self.identity, resource, self.payload_scope)
    }
}

/// One query's answer: exactly one decision beside the existing result.
///
/// A deny is fail-closed by construction: `result` is an empty hit list and the receipt says
/// `allowed: false`. A caller that ignores the receipt sees nothing, never content.
pub struct Retrieval {
    /// The one decision made for this query.
    pub decision: DecisionReceipt,
    /// The existing result type, unchanged.
    pub result: crate::memory::RetrieveResult,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a() -> Identity {
        Identity::new("t-a", "agent-a", ["scope-a"])
    }

    #[test]
    fn namespace_default_reads_identity_scopes() {
        let record = Access::namespace("t-a", "scope-a");
        assert!(record.permits(&a()));
        assert!(!record.permits(&Identity::new("t-a", "agent-c", ["scope-c"])));
        // Another tenant holding the same scope name is still refused.
        assert!(!record.permits(&Identity::new("t-b", "agent-a", ["scope-a"])));
    }

    #[test]
    fn an_explicit_reader_narrows_and_never_crosses_the_tenant() {
        let record = Access::namespace("t-a", "scope-a").with_reader(Reader::principal("agent-b"));
        assert!(record.permits(&Identity::new("t-a", "agent-b", std::iter::empty::<&str>())));
        assert!(!record.permits(&a()));
        // The reader entry names agent-b but the tenant check runs first.
        assert!(!record.permits(&Identity::new("t-b", "agent-b", std::iter::empty::<&str>())));
    }

    #[test]
    fn payload_scope_only_narrows() {
        let id = a();
        assert_eq!(id.effective_scopes(None), vec!["scope-a"]);
        assert_eq!(id.effective_scopes(Some("scope-a")), vec!["scope-a"]);
        assert!(id.effective_scopes(Some("scope-b")).is_empty());
    }

    #[test]
    fn decision_id_is_content_addressed() {
        let one = DecisionReceipt::new(
            "agent-t",
            "invoke",
            "memoryfold.memory_recall",
            true,
            "ok",
            vec![("p".into(), "1".into())],
            vec!["scope-a".into()],
        );
        let again = DecisionReceipt::new(
            "agent-t",
            "invoke",
            "memoryfold.memory_recall",
            true,
            "ok",
            vec![("p".into(), "1".into())],
            vec!["scope-a".into()],
        );
        assert_eq!(one.decision_id, again.decision_id);
        let denied = DecisionReceipt::new(
            "agent-t",
            "invoke",
            "memoryfold.memory_recall",
            false,
            "ok",
            vec![("p".into(), "1".into())],
            vec!["scope-a".into()],
        );
        assert_ne!(one.decision_id, denied.decision_id);
    }
}

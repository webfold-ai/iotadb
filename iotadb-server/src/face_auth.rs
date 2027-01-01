//! Who may reach the listener faces, and where they listen.
//!
//! The default is closed: every face (HTTP, RESP2, Postgres wire) requires a kleis API key, and the
//! listeners bind 127.0.0.1. Two opt-ins loosen that, and each needs an explicit *value*, not just a
//! variable that is set:
//!
//! - `IOTADB_ALLOW_NON_LOOPBACK_BIND=<the exact bind address>` to listen on anything but loopback;
//! - `IOTADB_ALLOW_UNAUTHENTICATED=i-understand-every-face-is-open` to run with no authentication.
//!
//! Unauthenticated and non-loopback together is refused outright: that pair is an open datastore on the
//! network. [`Policy::from_lookup`] is pure over an environment lookup so every rule is unit-tested.

use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use iotadb::http_stack::{BoxHandler, Request, Response, StatusCode};
use kleis::{CredentialStore, KeyCheck};

/// The kleis scope a key needs to use any listener face.
pub const ACCESS_SCOPE: &str = "iotadb:access";
/// The only value of `IOTADB_ALLOW_UNAUTHENTICATED` that enables unauthenticated mode.
pub const UNAUTH_ACK: &str = "i-understand-every-face-is-open";
pub const ENV_BIND: &str = "IOTADB_BIND";
pub const ENV_ALLOW_NON_LOOPBACK: &str = "IOTADB_ALLOW_NON_LOOPBACK_BIND";
pub const ENV_ALLOW_UNAUTH: &str = "IOTADB_ALLOW_UNAUTHENTICATED";
pub const ENV_KLEIS_DIR: &str = "IOTADB_KLEIS_DIR";
pub const ENV_AUTH_TENANT: &str = "IOTADB_AUTH_TENANT";
pub const ENV_PLAN_TENANT: &str = "IOTADB_PLAN_TENANT";
/// The default listen address.
pub const DEFAULT_BIND: &str = "127.0.0.1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthMode {
    /// Every face checks a kleis key for `tenant` with [`ACCESS_SCOPE`].
    Kleis { dir: String, tenant: String },
    /// The explicit opt-in: no authentication on any face.
    Unauthenticated,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub bind: String,
    /// The bind address is not loopback (and was acknowledged).
    pub non_loopback: bool,
    pub auth: AuthMode,
}

impl Policy {
    /// Resolve the policy from environment variables, through `get` (the raw value, if set). Fail closed:
    /// anything ambiguous or half-configured is an `Err` the server reports before it opens a store.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Policy, String> {
        let trimmed = |k: &str| {
            get(k)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        // An opt-in value is compared exactly (no trimming, no case folding). Empty counts as not set;
        // any other value that is not the expected one is an error, never a silent "off".
        let ack = |k: &str, expected: &str| -> Result<bool, String> {
            match get(k).filter(|v| !v.is_empty()) {
                None => Ok(false),
                Some(v) if v == expected => Ok(true),
                Some(_) => Err(format!(
                    "{k} is set to a value that is not exactly {expected:?}; refusing to start"
                )),
            }
        };

        let bind = trimmed(ENV_BIND).unwrap_or_else(|| DEFAULT_BIND.to_string());
        let ip: IpAddr = bind
            .parse()
            .map_err(|_| format!("{ENV_BIND}={bind:?} is not an IP address literal (hostnames are not accepted: they can resolve anywhere)"))?;
        let non_loopback = !ip.is_loopback();
        if non_loopback {
            let allowed = get(ENV_ALLOW_NON_LOOPBACK).unwrap_or_default();
            if allowed != bind {
                return Err(format!(
                    "{ENV_BIND}={bind} is not a loopback address. Listening on the network needs {ENV_ALLOW_NON_LOOPBACK}={bind} (the exact bind address) as well"
                ));
            }
        }

        let unauth = ack(ENV_ALLOW_UNAUTH, UNAUTH_ACK)?;
        let kleis_dir = trimmed(ENV_KLEIS_DIR);
        let auth = if unauth {
            if non_loopback {
                return Err(format!(
                    "{ENV_ALLOW_UNAUTH} together with a non-loopback {ENV_BIND} would put an open datastore on the network; refusing to start"
                ));
            }
            if kleis_dir.is_some() {
                return Err(format!("{ENV_ALLOW_UNAUTH} and {ENV_KLEIS_DIR} are both set; choose one, refusing to start"));
            }
            AuthMode::Unauthenticated
        } else {
            let tenant = match (trimmed(ENV_AUTH_TENANT), trimmed(ENV_PLAN_TENANT)) {
                (Some(a), Some(p)) if a != p => {
                    return Err(format!("{ENV_AUTH_TENANT} and {ENV_PLAN_TENANT} differ; one kleis tenant guards the faces and the plan API"));
                }
                (Some(t), _) | (None, Some(t)) => t,
                (None, None) => {
                    return Err(format!("authentication is required: set {ENV_KLEIS_DIR} and {ENV_AUTH_TENANT} (see SECURITY.md)"));
                }
            };
            let Some(dir) = kleis_dir else {
                return Err(format!(
                    "authentication is required: set {ENV_KLEIS_DIR} (see SECURITY.md)"
                ));
            };
            AuthMode::Kleis { dir, tenant }
        };
        Ok(Policy {
            bind,
            non_loopback,
            auth,
        })
    }

    /// Lines for the startup banner. The loosened states are impossible to miss.
    pub fn banner(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.non_loopback {
            out.push(format!("  bind  :{}  ** NON-LOOPBACK: reachable from the network ({ENV_ALLOW_NON_LOOPBACK} acknowledged) **", self.bind));
        } else {
            out.push(format!("  bind  :{}  (loopback)", self.bind));
        }
        match &self.auth {
            AuthMode::Kleis { tenant, .. } => out.push(format!(
                "  AUTH  kleis tenant {tenant}, scope {ACCESS_SCOPE}: HTTP Bearer, RESP2 AUTH <key>, Postgres password = key"
            )),
            AuthMode::Unauthenticated => out.push(format!(
                "  AUTH  ** DISABLED ({ENV_ALLOW_UNAUTH} acknowledged): every face is open to anything that can reach the listeners **"
            )),
        }
        out
    }

    /// Loud startup warnings for stderr; empty for the default (closed, loopback) configuration.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.non_loopback {
            out.push(format!(
                "iotadb-server: WARNING: listening on {} (not loopback), acknowledged by {ENV_ALLOW_NON_LOOPBACK}; every face is reachable from the network",
                self.bind
            ));
        }
        if self.auth == AuthMode::Unauthenticated {
            out.push(format!(
                "iotadb-server: WARNING: authentication is DISABLED by {ENV_ALLOW_UNAUTH}; HTTP, RESP2 and Postgres wire accept every connection"
            ));
        }
        out
    }
}

/// The `Authorization: Bearer <key>` value, if present and non-empty.
pub fn bearer(req: &Request) -> Option<&str> {
    req.headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|k| !k.is_empty())
}

/// The access key id of an AWS SigV4 `Authorization` header
/// (`AWS4-HMAC-SHA256 Credential=<id>/<date>/<region>/s3/aws4_request, ...`), if that is what the header is.
fn sigv4_access_key_id(header: &str) -> Option<&str> {
    let rest = header.strip_prefix("AWS4-HMAC-SHA256 ")?;
    let cred = rest
        .split(',')
        .map(str::trim)
        .find_map(|p| p.strip_prefix("Credential="))?;
    let id = cred.split('/').next()?.trim();
    (!id.is_empty()).then_some(id)
}

/// The key a request presents. HTTP clients send `Authorization: Bearer <key>`. The `/s3` object-store face is spoken
/// by S3 clients that can only send AWS SigV4, whose `Authorization` header is not a Bearer: there the **access key id
/// is the iotaDB key** (the client is configured with the key as both access key id and secret). The access key id is
/// checked against kleis exactly like a Bearer key; the SigV4 *signature* is NOT verified (the secret is the same
/// string and the same cleartext hop carries it), so the trust is that of a Bearer key. Only `/s3` paths accept this form.
pub fn credential(req: &Request) -> Option<&str> {
    if let Some(k) = bearer(req) {
        return Some(k);
    }
    let path = req.uri().path();
    if path == "/s3" || path.starts_with("/s3/") {
        return req
            .headers()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(sigv4_access_key_id);
    }
    None
}

/// Why a presented key was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// No key, or one kleis does not accept (unknown, revoked, expired, quarantined, inactive account, wrong tenant).
    Unauthorized(&'static str),
    /// A valid key of this tenant that lacks [`ACCESS_SCOPE`].
    MissingScope,
}

/// The listener faces' guard: kleis keys of one tenant carrying [`ACCESS_SCOPE`].
pub struct FaceAuth {
    store: Arc<Mutex<CredentialStore>>,
    tenant: String,
}

impl FaceAuth {
    pub fn new(store: Arc<Mutex<CredentialStore>>, tenant: impl Into<String>) -> Self {
        Self {
            store,
            tenant: tenant.into(),
        }
    }

    pub fn check(&self, key: &str) -> Result<(), Refusal> {
        self.principal(key).map(|_| ())
    }

    pub(crate) fn principal(&self, key: &str) -> Result<kleis::KeyMeta, Refusal> {
        let meta = self.tenant_principal(key)?;
        if !meta.scopes.iter().any(|s| s == ACCESS_SCOPE) {
            return Err(Refusal::MissingScope);
        }
        Ok(meta)
    }

    fn tenant_principal(&self, key: &str) -> Result<kleis::KeyMeta, Refusal> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let verdict = self
            .store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .verify_detailed(key, now);
        let meta = match verdict {
            KeyCheck::Valid(m) => m,
            other => return Err(Refusal::Unauthorized(other.code())),
        };
        if meta.tenant != self.tenant {
            return Err(Refusal::Unauthorized("WRONG_TENANT"));
        }
        Ok(meta)
    }

    fn check_http(&self, key: &str, req: &Request) -> Result<(), Refusal> {
        let meta = self.tenant_principal(key)?;
        if meta.scopes.iter().any(|s| s == ACCESS_SCOPE) {
            return Ok(());
        }
        // Stateless card preflight is available only to a repository writer of
        // the requested kind; it grants no repository data access.
        if bearer(req).is_some() && req.uri().path() == "/api/validate-yaml"
            && req.method() == iotadb::http_stack::Method::POST && req.body().len() <= 4_000_000 {
            if let Ok(input) = serde_json::from_slice::<serde_json::Value>(req.body()) {
                if let Some(kind) = input["repoType"].as_str().and_then(crate::hub_api::Kind::parse) {
                    let prefix = format!("iotadb:{}:", kind.scope());
                    if meta.scopes.iter().any(|scope| scope.strip_prefix(&prefix)
                        .and_then(|scope| scope.strip_suffix(":write"))
                        .is_some_and(|repo| repository_scope(kind, repo, true).as_ref() == Some(scope))) {
                        return Ok(());
                    }
                }
            }
        }
        // Dataset-only credentials are deliberately incapable of using the
        // other HTTP and wire faces, including raw S3 mutation.
        if bearer(req).is_some() && hub_permission(req).is_some_and(|(kind, repo, write)| {
            let writer = format!("iotadb:{}:{repo}:write", kind.scope());
            let reader = format!("iotadb:{}:{repo}:read", kind.scope());
            meta.scopes.iter().any(|s| s == &writer || (!write && s == &reader))
        }) {
            Ok(())
        } else {
            Err(Refusal::MissingScope)
        }
    }

    pub(crate) fn permits(&self, subject: &str, object: &str, relation: &str) -> bool {
        self.store
            .lock()
            .is_ok_and(|store| store.rel_check(&self.tenant, object, relation, subject))
    }
}

/// Exact route-scoped capability. No percent encoding, dot components,
/// wildcard scopes, or arbitrary paths are accepted. Broad iotadb:access
/// remains an operator credential; do not give it to dataset consumers.
pub fn dataset_scope(repo: &str, write: bool) -> Option<String> {
    repository_scope(crate::hub_api::Kind::Dataset, repo, write)
}

pub fn model_scope(repo: &str, write: bool) -> Option<String> {
    repository_scope(crate::hub_api::Kind::Model, repo, write)
}

fn repository_scope(kind: crate::hub_api::Kind, repo: &str, write: bool) -> Option<String> {
    let (org, name) = repo.split_once('/')?;
    if !kind.valid_repo(org, name) { return None; }
    Some(format!("iotadb:{}:{org}/{name}:{}", kind.scope(), if write { "write" } else { "read" }))
}

fn hub_permission(req: &Request) -> Option<(crate::hub_api::Kind, String, bool)> {
    use crate::hub_api::Kind;
    use iotadb::http_stack::Method;
    let path = req.uri().path();
    if path == "/api/repos/create" && req.method() == Method::POST {
        let body: serde_json::Value = serde_json::from_slice(req.body()).ok()?;
        let kind = Kind::parse(body.get("type").map_or(Some("model"), |v| v.as_str())?)?;
        let repo = format!("{}/{}", body["organization"].as_str()?, body["name"].as_str()?);
        repository_scope(kind, &repo, true)?;
        return Some((kind, repo, true));
    }
    let parts: Vec<_> = path.strip_prefix('/')?.split('/').collect();
    if !parts.iter().all(|p| crate::hub_api::component(p)) { return None; }
    let reading = req.method() == Method::GET || req.method() == Method::HEAD;
    let lfs_write = || {
        let body: serde_json::Value = serde_json::from_slice(req.body()).ok()?;
        match body["operation"].as_str()? { "upload" => Some(true), "download" => Some(false), _ => None }
    };
    let kind_for = |part: &str| match part { "datasets" => Some(Kind::Dataset), "models" => Some(Kind::Model), _ => None };
    let (kind, org, repo, write) = match parts.as_slice() {
        ["api", kind, org, repo] if req.method() == Method::GET => (kind_for(kind)?, *org, *repo, false),
        ["api", kind, org, repo, "refs"] if req.method() == Method::GET => (kind_for(kind)?, *org, *repo, false),
        ["api", kind, org, repo, "revision" | "tree", _] if req.method() == Method::GET => (kind_for(kind)?, *org, *repo, false),
        ["api", kind, org, repo, "preupload" | "commit", "main"] if req.method() == Method::POST => (kind_for(kind)?, *org, *repo, true),
        ["datasets", org, repo, "info", "lfs", "objects", "batch"] if req.method() == Method::POST =>
            (Kind::Dataset, *org, repo.strip_suffix(".git")?, lfs_write()?),
        [org, repo, "info", "lfs", "objects", "batch"] if req.method() == Method::POST =>
            (Kind::Model, *org, repo.strip_suffix(".git")?, lfs_write()?),
        ["datasets", org, repo, "resolve", _, rest @ ..] if reading && !rest.is_empty() => (Kind::Dataset, *org, *repo, false),
        [org, repo, "resolve", _, rest @ ..] if reading && !rest.is_empty() => (Kind::Model, *org, *repo, false),
        ["s3", "hf", org, repo, "main"] if reading => (Kind::Dataset, *org, *repo, false),
        ["s3", "hf", org, repo, "objects" | "revisions", digest] if reading && crate::hub_api::hex(digest) => (Kind::Dataset, *org, *repo, false),
        _ => return None,
    };
    let repo = format!("{org}/{repo}");
    repository_scope(kind, &repo, write)?;
    Some((kind, repo, write))
}

impl iotadb::resp::Authenticator for FaceAuth {
    fn accepts(&self, secret: &str) -> bool {
        match self.check(secret) {
            Ok(()) => true,
            Err(r) => {
                eprintln!("iotadb-server: a wire face refused a key: {r:?}");
                false
            }
        }
    }
}

fn refusal_response(r: Refusal) -> Response {
    match r {
        Refusal::Unauthorized(_) => Response::new(
            StatusCode::UNAUTHORIZED,
            b"{\"error\":\"unauthorized\"}".to_vec(),
        )
        .with_header(
            "content-type",
            iotadb::http_stack::header_value("application/json"),
        )
        .with_header(
            "www-authenticate",
            iotadb::http_stack::header_value("Bearer"),
        ),
        Refusal::MissingScope => Response::new(
            StatusCode::FORBIDDEN,
            format!("{{\"error\":\"missing scope {ACCESS_SCOPE}\"}}").into_bytes(),
        )
        .with_header(
            "content-type",
            iotadb::http_stack::header_value("application/json"),
        ),
    }
}

/// A router middleware (for `Router::layer`) that refuses every request without a valid key. The key is
/// checked, and the store's lock released, before the inner handler is awaited.
///
/// `Router::layer` wraps every route and the fallback at dispatch time, but `merge`/`nest` drop a merged
/// router's middlewares: apply this to the FINAL router, after every mount, and give it a fallback so an
/// unmatched path is refused with 401 rather than answered by the bare 404.
pub fn http_gate(auth: Arc<FaceAuth>) -> impl Fn(BoxHandler) -> BoxHandler + Send + Sync + 'static {
    move |inner: BoxHandler| {
        let auth = auth.clone();
        let gated: BoxHandler = Arc::new(move |req: Request| {
            let verdict = match credential(&req) {
                Some(key) => auth.check_http(key, &req),
                None => Err(Refusal::Unauthorized("MISSING")),
            };
            match verdict {
                Ok(()) => inner(req),
                Err(r) => {
                    eprintln!("iotadb-server: HTTP refused a request: {r:?}");
                    Box::pin(async move { refusal_response(r) })
                        as Pin<Box<dyn std::future::Future<Output = Response> + Send>>
                }
            }
        });
        gated
    }
}

/// The answer for a path no route matches. Behind [`http_gate`] an unauthenticated caller never sees it.
pub async fn not_found(_req: Request) -> Response {
    Response::new(StatusCode::NOT_FOUND, b"{\"error\":\"not found\"}".to_vec()).with_header(
        "content-type",
        iotadb::http_stack::header_value("application/json"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use iotadb::http_stack::{Method, Router, Uri};
    use iotadb::resp::Authenticator;
    use kleis::CreateKeyMeta;

    fn policy(pairs: &[(&str, &str)]) -> Result<Policy, String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        Policy::from_lookup(|k| m.get(k).cloned())
    }

    const KLEIS: &[(&str, &str)] = &[(ENV_KLEIS_DIR, "/k"), (ENV_AUTH_TENANT, "acme")];

    fn with(extra: &[(&'static str, &'static str)]) -> Vec<(&'static str, &'static str)> {
        let mut v: Vec<_> = KLEIS.to_vec();
        v.extend_from_slice(extra);
        v
    }

    #[test]
    fn default_binds_loopback_and_requires_kleis() {
        let p = policy(KLEIS).unwrap();
        assert_eq!(p.bind, "127.0.0.1");
        assert!(!p.non_loopback);
        assert_eq!(
            p.auth,
            AuthMode::Kleis {
                dir: "/k".into(),
                tenant: "acme".into()
            }
        );
        assert!(p.warnings().is_empty());
    }

    #[test]
    fn with_nothing_configured_the_server_refuses_to_start() {
        assert!(policy(&[]).is_err());
        assert!(
            policy(&[(ENV_KLEIS_DIR, "/k")]).is_err(),
            "a credential store without a tenant"
        );
        assert!(
            policy(&[(ENV_AUTH_TENANT, "acme")]).is_err(),
            "a tenant without a credential store"
        );
    }

    #[test]
    fn the_plan_tenant_doubles_as_the_auth_tenant_unless_they_differ() {
        let p = policy(&[(ENV_KLEIS_DIR, "/k"), (ENV_PLAN_TENANT, "acme")]).unwrap();
        assert_eq!(
            p.auth,
            AuthMode::Kleis {
                dir: "/k".into(),
                tenant: "acme".into()
            }
        );
        assert!(policy(&[
            (ENV_KLEIS_DIR, "/k"),
            (ENV_PLAN_TENANT, "a"),
            (ENV_AUTH_TENANT, "b")
        ])
        .is_err());
    }

    #[test]
    fn a_non_loopback_bind_needs_the_exact_address_acknowledged() {
        for ack in [
            None,
            Some(""),
            Some("1"),
            Some("true"),
            Some("yes"),
            Some("0.0.0.0 "),
            Some("192.0.2.5"),
        ] {
            let mut extra = vec![(ENV_BIND, "0.0.0.0")];
            if let Some(a) = ack {
                extra.push((ENV_ALLOW_NON_LOOPBACK, a));
            }
            assert!(
                policy(&with(&extra)).is_err(),
                "ack {ack:?} must not open 0.0.0.0"
            );
        }
        let p = policy(&with(&[
            (ENV_BIND, "0.0.0.0"),
            (ENV_ALLOW_NON_LOOPBACK, "0.0.0.0"),
        ]))
        .unwrap();
        assert!(p.non_loopback);
        let banner = p.banner().join("\n");
        assert!(
            banner.contains("NON-LOOPBACK") && banner.contains("0.0.0.0"),
            "{banner}"
        );
        assert_eq!(p.warnings().len(), 1);
    }

    #[test]
    fn loopback_forms_need_no_acknowledgement_and_hostnames_are_refused() {
        assert!(policy(&with(&[(ENV_BIND, "127.0.0.1")])).is_ok());
        assert!(policy(&with(&[(ENV_BIND, "::1")])).is_ok());
        assert!(policy(&with(&[(ENV_BIND, "127.9.9.9")])).is_ok());
        assert!(policy(&with(&[(ENV_BIND, "localhost")])).is_err());
        assert!(policy(&with(&[(ENV_BIND, "::")])).is_err());
    }

    #[test]
    fn the_unauthenticated_opt_in_cannot_be_enabled_by_accident() {
        for v in [
            "1",
            "true",
            "TRUE",
            "yes",
            "on",
            "y",
            "i-understand",
            " i-understand-every-face-is-open",
            "I-UNDERSTAND-EVERY-FACE-IS-OPEN",
        ] {
            assert!(
                policy(&[(ENV_ALLOW_UNAUTH, v)]).is_err(),
                "{v:?} must not enable unauthenticated mode"
            );
            assert!(
                policy(&with(&[(ENV_ALLOW_UNAUTH, v)])).is_err(),
                "{v:?} (with kleis configured) must not either"
            );
        }
        // Empty is "not set": it does not enable the mode, and so the server still needs kleis.
        assert!(policy(&[(ENV_ALLOW_UNAUTH, "")]).is_err());
        // The exact value does, and only on loopback, banner and warning included.
        let p = policy(&[(ENV_ALLOW_UNAUTH, UNAUTH_ACK)]).unwrap();
        assert_eq!(p.auth, AuthMode::Unauthenticated);
        assert!(p.banner().join("\n").contains("DISABLED"));
        assert!(p.warnings()[0].contains("DISABLED"));
    }

    #[test]
    fn unauthenticated_plus_non_loopback_is_refused_even_with_both_acknowledgements() {
        let r = policy(&[
            (ENV_BIND, "0.0.0.0"),
            (ENV_ALLOW_NON_LOOPBACK, "0.0.0.0"),
            (ENV_ALLOW_UNAUTH, UNAUTH_ACK),
        ]);
        assert!(r.unwrap_err().contains("open datastore on the network"));
    }

    #[test]
    fn unauthenticated_with_a_credential_store_is_ambiguous_and_refused() {
        assert!(policy(&with(&[(ENV_ALLOW_UNAUTH, UNAUTH_ACK)])).is_err());
    }

    // ── the gate, against a real kleis store ─────────────────────────────────────────────────────

    static DIRS: AtomicUsize = AtomicUsize::new(0);

    struct Rig {
        auth: Arc<FaceAuth>,
        good: String,
        no_scope: String,
        other_tenant: String,
        revoked: String,
        dir: std::path::PathBuf,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn mint(
        store: &mut CredentialStore,
        tenant: &str,
        label: &str,
        scopes: &[&str],
    ) -> (String, String) {
        let meta = CreateKeyMeta {
            owner_sub: label.into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
            ..CreateKeyMeta::default()
        };
        let k = store
            .create_with_meta(tenant, label, label, None, 1, meta)
            .expect("key");
        (k.key, k.id)
    }

    fn rig() -> Rig {
        let n = DIRS.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("iotadb-face-auth-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = CredentialStore::open(&dir).expect("kleis");
        let (good, _) = mint(&mut store, "acme", "good", &[ACCESS_SCOPE]);
        let (no_scope, _) = mint(&mut store, "acme", "plan-only", &["plan:read"]);
        let (other_tenant, _) = mint(&mut store, "other", "stranger", &[ACCESS_SCOPE]);
        let (revoked, rid) = mint(&mut store, "acme", "revoked", &[ACCESS_SCOPE]);
        store.revoke("acme", &rid).expect("revoke");
        let auth = Arc::new(FaceAuth::new(Arc::new(Mutex::new(store)), "acme"));
        Rig {
            auth,
            good,
            no_scope,
            other_tenant,
            revoked,
            dir,
        }
    }

    /// A router shaped like the server's: routes, a merge, then (when `auth` is given) a fallback and the gate on the final router.
    fn router(auth: Option<Arc<FaceAuth>>) -> Router {
        let a = Router::new().route(Method::GET, "/", |_req| async {
            Response::new(StatusCode::OK, b"root".to_vec())
        });
        let b = Router::new().route(Method::POST, "/rel/write", |_req| async {
            Response::new(StatusCode::OK, b"written".to_vec())
        });
        let r = a.merge(b);
        match auth {
            Some(auth) => r.fallback(not_found).layer(http_gate(auth)),
            None => r,
        }
    }

    async fn call(r: &Router, method: Method, path: &str, header: Option<String>) -> u16 {
        let uri: Uri = path.parse().unwrap();
        let mut req = Request::new(method, uri);
        if let Some(h) = header {
            req = req.with_header(
                "authorization",
                iotadb::http_stack::header_value(h.as_str()),
            );
        }
        r.handle(req).await.status().as_u16()
    }

    fn bearer_of(k: &str) -> Option<String> {
        Some(format!("Bearer {k}"))
    }

    #[tokio::test]
    async fn http_refuses_every_unauthenticated_request_including_root_and_unknown_paths() {
        let k = rig();
        let r = router(Some(k.auth.clone()));
        assert_eq!(
            call(&r, Method::GET, "/", None).await,
            401,
            "GET / was the audit's finding"
        );
        assert_eq!(call(&r, Method::POST, "/rel/write", None).await, 401);
        assert_eq!(
            call(&r, Method::GET, "/no/such/route", None).await,
            401,
            "a bare 404 would skip the guard"
        );
        for (name, key) in [
            ("garbage", "garbage"),
            ("revoked", k.revoked.as_str()),
            ("other tenant", k.other_tenant.as_str()),
        ] {
            assert_eq!(
                call(&r, Method::GET, "/", bearer_of(key)).await,
                401,
                "{name}"
            );
        }
        assert_eq!(
            call(&r, Method::GET, "/", bearer_of(&k.no_scope)).await,
            403,
            "a valid key without the access scope"
        );
        assert_eq!(
            call(&r, Method::GET, "/", Some(format!("Basic {}", k.good))).await,
            401,
            "Bearer is the only accepted form"
        );
    }

    #[tokio::test]
    async fn http_serves_an_authenticated_request_on_every_route() {
        let k = rig();
        let r = router(Some(k.auth.clone()));
        assert_eq!(call(&r, Method::GET, "/", bearer_of(&k.good)).await, 200);
        assert_eq!(
            call(&r, Method::POST, "/rel/write", bearer_of(&k.good)).await,
            200,
            "a merged route is gated too"
        );
        assert_eq!(
            call(&r, Method::GET, "/no/such/route", bearer_of(&k.good)).await,
            404,
            "authenticated callers get the real 404"
        );
    }

    fn sigv4_of(key: &str) -> Option<String> {
        Some(format!(
            "AWS4-HMAC-SHA256 Credential={key}/20261129/auto/s3/aws4_request, SignedHeaders=host;x-amz-date, Signature=00"
        ))
    }

    #[tokio::test]
    async fn s3_accepts_a_sigv4_access_key_id_that_is_a_scoped_key_and_nothing_else_does() {
        let k = rig();
        let r = router(Some(k.auth.clone()));
        // The gate passes (the test router has no /s3 route, so an authenticated caller sees the real 404).
        assert_eq!(
            call(&r, Method::PUT, "/s3/bucket/obj", sigv4_of(&k.good)).await,
            404
        );
        // The same refusals as for a Bearer key.
        assert_eq!(
            call(&r, Method::PUT, "/s3/bucket/obj", sigv4_of("garbage")).await,
            401
        );
        assert_eq!(
            call(&r, Method::PUT, "/s3/bucket/obj", sigv4_of(&k.revoked)).await,
            401
        );
        assert_eq!(
            call(&r, Method::PUT, "/s3/bucket/obj", sigv4_of(&k.other_tenant)).await,
            401
        );
        assert_eq!(
            call(&r, Method::PUT, "/s3/bucket/obj", sigv4_of(&k.no_scope)).await,
            403
        );
        assert_eq!(call(&r, Method::PUT, "/s3/bucket/obj", None).await, 401);
        // A malformed SigV4 header carries no key.
        assert_eq!(
            call(
                &r,
                Method::PUT,
                "/s3/bucket/obj",
                Some("AWS4-HMAC-SHA256 SignedHeaders=host".into())
            )
            .await,
            401
        );
        // Control: SigV4 is accepted ONLY on /s3, never on the other HTTP routes or a look-alike prefix.
        for path in ["/", "/rel/write", "/s3x/bucket", "/lake/c/search"] {
            assert_eq!(
                call(&r, Method::GET, path, sigv4_of(&k.good)).await,
                401,
                "SigV4 must not authenticate {path}"
            );
        }
    }

    /// Negative control: the same router without the gate answers the unauthenticated request.
    #[tokio::test]
    async fn without_the_gate_the_same_request_is_served() {
        let r = router(None);
        assert_eq!(call(&r, Method::GET, "/", None).await, 200);
        assert_eq!(call(&r, Method::POST, "/rel/write", None).await, 200);
    }

    #[test]
    fn the_wire_authenticator_accepts_only_scoped_keys_of_the_tenant() {
        let k = rig();
        assert!(k.auth.accepts(&k.good));
        assert!(!k.auth.accepts(&k.no_scope));
        assert!(!k.auth.accepts(&k.other_tenant));
        assert!(!k.auth.accepts(&k.revoked));
        assert!(!k.auth.accepts(""));
    }
}

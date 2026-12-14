//! **The masquerade** — speak Unkey's and Vault/OpenBao's wire APIs so unmodified clients connect,
//! exactly as `reference-cli db pg`/`db redis` masquerade the Postgres/RESP wires. The engine is `kleis`; this
//! is the thin translation, the "slim binding." Logic is `handle(store, req) -> Response` (testable
//! without a socket); `main.rs` wraps it in a TCP loop.
//!
//! Routes (the core flows):
//!   * **Unkey** — `POST /v1/keys.createKey` · `keys.verifyKey` · `keys.deleteKey` (Bearer = a tenant
//!     root token).
//!   * **Vault KV v2** — `GET|POST /v1/secret/data/{path}` · `DELETE` · `POST /v1/sys/unseal` ·
//!     `GET /v1/sys/seal-status` (X-Vault-Token = a tenant root token; secret ops require an unsealed
//!     store).
//!   * **Platform-internal** ([`handle_with`] only; each behind its OWN service token, never a tenant
//!     root, each off — 404 — without one):
//!     `POST /v1/keys.resolve` ("which tenant owns this key?" for a service that does not know the
//!     tenant), and the key-administration family `POST /v1/keys.issue` · `keys.list` · `keys.revoke`
//!     (explicit tenant id in the body; `keys.issue` enforces that a key never carries a scope its
//!     issuer does not hold).
//!
//! **Tenants are identifiers, roots are secrets.** A tenant is an explicit non-secret id
//! ([`valid_tenant_id`]); a root token is a separate secret that maps to one ([`TenantRoots`], a
//! configured set of `{sha256(root token) → tenant id}`). The tenant id is what appears in storage keys,
//! relations, audit events and responses — never a bearer. Every comparison of a presented token is
//! constant time ([`TenantRoots::authenticate`], the gates).
//!
//! kleis, not Unkey, is the key authority: the Unkey routes only let unmodified Unkey clients connect.

use crate::json::{parse, Json};
use crate::sha256::sha256;
use crate::{ct_eq, CreateKeyMeta, CredentialStore, KeyCheck, KeyMeta, KeyRateLimit};
use std::io::Read;
use std::path::Path;

/// A parsed HTTP request.
#[derive(Debug, Clone, Default)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn bearer(&self) -> Option<&str> {
        self.header("authorization")
            .and_then(|h| h.strip_prefix("Bearer "))
    }
    fn vault_token(&self) -> Option<&str> {
        self.header("x-vault-token")
    }
    /// `X-Kleis-Subject`: the principal the caller is acting for. When present, secret reads are
    /// additionally gated by the `secret:{path}#read` relation (`can_read`), not only the root token.
    fn subject(&self) -> Option<&str> {
        self.header("x-kleis-subject")
    }
    fn json(&self) -> Option<Json> {
        parse(&self.body)
    }

    /// Parse raw HTTP/1.1 request bytes (for the socket loop).
    pub fn parse(raw: &[u8]) -> Option<Request> {
        let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = std::str::from_utf8(&raw[..split]).ok()?;
        let mut lines = head.split("\r\n");
        let mut req_line = lines.next()?.split_whitespace();
        let method = req_line.next()?.to_string();
        let path = req_line.next()?.to_string();
        let mut headers = Vec::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
        let body = String::from_utf8_lossy(&raw[split + 4..]).into_owned();
        Some(Request {
            method,
            path,
            headers,
            body,
        })
    }
}

/// An HTTP response (JSON body).
#[derive(Debug, Clone)]
pub struct Response {
    pub status: u16,
    pub body: String,
}

impl Response {
    fn json(status: u16, v: Json) -> Response {
        Response {
            status,
            body: v.to_string(),
        }
    }
    fn ok(v: Json) -> Response {
        Response::json(200, v)
    }
    fn err(status: u16, msg: &str) -> Response {
        Response::json(
            status,
            Json::Obj(vec![("error".into(), Json::Str(msg.into()))]),
        )
    }

    /// Serialize to HTTP/1.1 response bytes.
    pub fn write(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            204 => "No Content",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            409 => "Conflict",
            413 => "Payload Too Large",
            429 => "Too Many Requests",
            503 => "Service Unavailable",
            _ => "Status",
        };
        format!(
            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.status,
            reason,
            self.body.len(),
            self.body
        )
        .into_bytes()
    }
}

fn obj(fields: Vec<(&str, Json)>) -> Json {
    Json::Obj(
        fields
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn string_array(v: Option<&Json>) -> Vec<String> {
    match v {
        Some(Json::Arr(items)) => items
            .iter()
            .filter_map(Json::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

fn rate_limit(v: Option<&Json>) -> Option<KeyRateLimit> {
    let obj = v?;
    let tokens = obj
        .get("tokens")
        .or_else(|| obj.get("limit"))
        .and_then(Json::as_u64)? as u32;
    let refill_rate = obj.get("refillRate").and_then(Json::as_u64).unwrap_or(0) as u32;
    let refill_interval = obj
        .get("refillInterval")
        .and_then(Json::as_u64)
        .unwrap_or(0) as u32;
    Some(KeyRateLimit {
        tokens,
        refill_rate,
        refill_interval,
    })
}

fn scopes_json(scopes: &[String]) -> Json {
    Json::Arr(scopes.iter().cloned().map(Json::Str).collect())
}

fn key_json(meta: &KeyMeta) -> Json {
    obj(vec![
        ("id", Json::Str(meta.id.clone())),
        ("keyId", Json::Str(meta.id.clone())),
        ("ownerId", Json::Str(meta.owner.clone())),
        ("name", Json::Str(meta.name.clone())),
        ("createdAt", Json::Num(meta.created as f64 * 1000.0)),
        (
            "expires",
            meta.expires
                .map(|e| Json::Num(e as f64 * 1000.0))
                .unwrap_or(Json::Null),
        ),
        (
            "meta",
            obj(vec![
                ("ownerSub", Json::Str(meta.owner_sub.clone())),
                ("scopes", scopes_json(&meta.scopes)),
                ("scope", scopes_json(&meta.scopes)),
            ]),
        ),
        (
            "ratelimit",
            meta.rate_limit
                .as_ref()
                .map(|r| {
                    obj(vec![
                        ("limit", Json::Num(r.tokens as f64)),
                        ("tokens", Json::Num(r.tokens as f64)),
                        ("refillRate", Json::Num(r.refill_rate as f64)),
                        ("refillInterval", Json::Num(r.refill_interval as f64)),
                    ])
                })
                .unwrap_or(Json::Null),
        ),
    ])
}

/// Scopes the request names: `scope` (string), `scopes` (array) and `authorization.permissions`
/// (array). ALL named scopes are required (exact match; no wildcards).
fn requested_scopes(body: &Json) -> Vec<String> {
    let mut out = string_array(body.get("scopes"));
    if let Some(s) = body.get("scope").and_then(Json::as_str) {
        out.push(s.to_string());
    }
    if let Some(auth) = body.get("authorization") {
        out.extend(string_array(auth.get("permissions")));
    }
    out
}

/// A denial: `valid:false`, a stable `code`, and whatever `extra` fields the route reports.
fn denied(status: u16, code: &str, extra: Vec<(&str, Json)>) -> Response {
    let mut fields = vec![
        ("valid", Json::Bool(false)),
        ("code", Json::Str(code.into())),
    ];
    fields.extend(extra);
    Response::json(status, obj(fields))
}

/// `Some(denial)` iff `meta` does not hold every scope in `scopes` (exact match; no wildcards): the
/// scope is on the key itself or granted through the policy graph. Shared by `verifyKey` and `resolve`.
fn scope_denial(
    store: &CredentialStore,
    meta: &KeyMeta,
    scopes: &[String],
    epoch: &Json,
    extra: Vec<(&str, Json)>,
) -> Option<Response> {
    let all_held = scopes
        .iter()
        .all(|scope| meta.scopes.contains(scope) || store.check(&meta.tenant, &meta.id, scope));
    if all_held {
        return None;
    }
    let mut fields = vec![
        ("keyId", Json::Str(meta.id.clone())),
        ("epoch", epoch.clone()),
    ];
    fields.extend(extra);
    Some(denied(403, "INSUFFICIENT_PERMISSIONS", fields))
}

/// Consume one unit of the key's rate limit (shared by `verifyKey` and `resolve`, so both spend the
/// SAME per-key budget). `Ok(Null)` for an unlimited key, `Ok(state)` when admitted, `Err(response)`
/// when the window is spent (429) or the counter cannot be written (503, fail closed).
fn consume_rate_limit(
    store: &mut CredentialStore,
    meta: &KeyMeta,
    now: u64,
    epoch: &Json,
) -> Result<Json, Response> {
    let Some(r) = &meta.rate_limit else {
        return Ok(Json::Null);
    };
    let interval = if r.refill_interval > 0 {
        u64::from(r.refill_interval)
    } else {
        60
    };
    let window = now / interval;
    let reset_ms = Json::Num(((window + 1) * interval) as f64 * 1000.0);
    match store.ratelimit(&meta.id, window, r.tokens) {
        Ok(true) => {
            let used = store.ratelimit_used(&meta.id, window);
            Ok(obj(vec![
                ("limit", Json::Num(f64::from(r.tokens))),
                ("tokens", Json::Num(f64::from(r.tokens))),
                (
                    "remaining",
                    Json::Num(f64::from(r.tokens.saturating_sub(used))),
                ),
                ("reset", reset_ms),
            ]))
        }
        Ok(false) => Err(denied(
            429,
            "RATE_LIMITED",
            vec![
                ("keyId", Json::Str(meta.id.clone())),
                (
                    "retryAfter",
                    Json::Num(((window + 1) * interval - now) as f64),
                ),
                (
                    "ratelimit",
                    obj(vec![
                        ("limit", Json::Num(f64::from(r.tokens))),
                        ("remaining", Json::Num(0.0)),
                        ("reset", reset_ms),
                    ]),
                ),
                ("epoch", epoch.clone()),
            ],
        )),
        Err(e) => Err(Response::err(503, &e.to_string())),
    }
}

/// `keys.verifyKey`: tenant-scoped (a key of another tenant is indistinguishable from an unknown
/// one), scope-enforcing, and rate-limit-enforcing. The reported `ratelimit` is the truth: each
/// successful verification of a limited key consumes one unit of a fixed window (`refillInterval`
/// seconds, or 60 when unset) of `tokens` units, the same `fold` accumulator the store exposes; once
/// spent the answer is HTTP 429 with `valid:false`, `code:"RATE_LIMITED"`. A store error while
/// counting fails closed (503). Token-bucket refill (`refillRate`) is NOT modelled.
fn verify_key(store: &mut CredentialStore, tenant: &str, req: &Request, now: u64) -> Response {
    let body = req.json().unwrap_or(Json::Null);
    let Some(key) = body.get("key").and_then(Json::as_str) else {
        return Response::ok(obj(vec![("valid", Json::Bool(false))]));
    };
    let meta = match store.verify_detailed(key, now) {
        KeyCheck::Valid(m) if m.tenant == tenant => m,
        KeyCheck::Valid(_) | KeyCheck::Unknown => {
            return Response::ok(obj(vec![("valid", Json::Bool(false))]));
        }
        other => {
            // A reason code only for a key of THIS tenant. Every outcome for another tenant's key
            // (revoked, expired, quarantined, inactive account, ...) is the same generic answer as
            // an unknown key, so the code cannot be used to probe other tenants.
            if store.key_tenant(key).as_deref() != Some(tenant) {
                return Response::ok(obj(vec![("valid", Json::Bool(false))]));
            }
            return Response::ok(obj(vec![
                ("valid", Json::Bool(false)),
                ("code", Json::Str(other.code().into())),
            ]));
        }
    };
    let epoch = Json::Num(store.epoch() as f64);
    if let Some(d) = scope_denial(store, &meta, &requested_scopes(&body), &epoch, vec![]) {
        return d;
    }
    let ratelimit = match consume_rate_limit(store, &meta, now, &epoch) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    Response::ok(obj(vec![
        ("valid", Json::Bool(true)),
        ("keyId", Json::Str(meta.id.clone())),
        ("ownerId", Json::Str(meta.owner.clone())),
        ("name", Json::Str(meta.name.clone())),
        (
            "meta",
            obj(vec![
                ("ownerSub", Json::Str(meta.owner_sub.clone())),
                ("scopes", scopes_json(&meta.scopes)),
                ("scope", scopes_json(&meta.scopes)),
            ]),
        ),
        ("ratelimit", ratelimit),
        ("epoch", epoch),
    ]))
}

// ── tenant ids, root tokens, service tokens ────────────────────────────────────────────────────────

/// Longest tenant id.
pub const MAX_TENANT_ID_LEN: usize = 64;

/// Is `s` a tenant id? `[A-Za-z0-9][A-Za-z0-9_-]{0,63}` — the same rule the customer portal applies.
/// No `:`, `|`, `#`, whitespace or control character, so an id can never alias another storage
/// coordinate (`{tenant}:{rest}` keys) or shift the fields of a record, and it is plainly an
/// identifier rather than a token (a 32+ byte root token is longer than any id can be).
#[must_use]
pub fn valid_tenant_id(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= MAX_TENANT_ID_LEN
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
}

/// A service or root token: at least [`MIN_SERVICE_TOKEN_LEN`] printable ASCII bytes, no spaces.
fn validate_secret_token(what: &str, token: &str) -> Result<(), String> {
    if token.len() < MIN_SERVICE_TOKEN_LEN {
        return Err(format!(
            "{what} must be at least {MIN_SERVICE_TOKEN_LEN} bytes"
        ));
    }
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(format!("{what} must be printable ASCII without spaces"));
    }
    Ok(())
}

/// Read a secret file: a regular file, owner-only (`0600`; any group/other bit is refused), at most 1 KiB,
/// one trailing newline tolerated. `what` names it in errors, which never contain the content.
pub fn read_secret_file(path: &Path, what: &str) -> Result<String, String> {
    let file = std::fs::File::open(path)
        .map_err(|e| format!("cannot open {what} file {}: {e}", path.display()))?;
    let md = file
        .metadata()
        .map_err(|e| format!("cannot stat {what} file: {e}"))?;
    if !md.is_file() {
        return Err(format!("the {what} file is not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if md.permissions().mode() & 0o077 != 0 {
            return Err(format!(
                "the {what} file {} must be mode 0600 (owner only)",
                path.display()
            ));
        }
    }
    let mut raw = String::new();
    file.take(1025)
        .read_to_string(&mut raw)
        .map_err(|e| format!("cannot read {what} file: {e}"))?;
    if raw.len() > 1024 {
        return Err(format!("the {what} file is larger than 1 KiB"));
    }
    Ok(raw
        .strip_suffix("\r\n")
        .or_else(|| raw.strip_suffix('\n'))
        .unwrap_or(&raw)
        .to_string())
}

/// The configured tenant roots: `{sha256(root token) → tenant id}`. Several roots may map to one tenant
/// (rotation overlap); a digest maps to exactly one tenant. Only digests are kept, so a configuration
/// file or a memory dump of this struct yields no usable token, and the tenant id — which appears in
/// storage, relations, audit events and responses — is never derived from a secret.
///
/// An empty set authenticates nothing: every root-authenticated route answers 401.
#[derive(Clone, Default)]
pub struct TenantRoots {
    entries: Vec<([u8; 32], String)>,
    reserved: Vec<String>,
}

impl std::fmt::Debug for TenantRoots {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantRoots")
            .field("roots", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl TenantRoots {
    /// No roots.
    #[must_use]
    pub fn new() -> TenantRoots {
        TenantRoots::default()
    }

    /// Refuse to map any root to one of these tenant ids (e.g. an internal tenant that holds platform
    /// secrets and must never be reachable through a root token). Call before adding roots.
    #[must_use]
    pub fn with_reserved<I: IntoIterator<Item = S>, S: Into<String>>(
        mut self,
        reserved: I,
    ) -> TenantRoots {
        self.reserved = reserved.into_iter().map(Into::into).collect();
        self
    }

    /// One root: convenience for tests and single-tenant embeddings.
    pub fn single(tenant: &str, token: &str) -> Result<TenantRoots, String> {
        let mut r = TenantRoots::new();
        r.add_token(tenant, token)?;
        Ok(r)
    }

    /// Map the root `token` to `tenant`. The token must be 32+ printable ASCII bytes (no spaces) and must
    /// not equal the tenant id (a secret is never an identifier).
    pub fn add_token(&mut self, tenant: &str, token: &str) -> Result<(), String> {
        validate_secret_token("a root token", token)?;
        self.add_digest(tenant, sha256(token.as_bytes()))
    }

    /// Map the root token with SHA-256 `digest` to `tenant`.
    pub fn add_digest(&mut self, tenant: &str, digest: [u8; 32]) -> Result<(), String> {
        if !valid_tenant_id(tenant) {
            return Err(format!(
                "{tenant:?} is not a valid tenant id (1..={MAX_TENANT_ID_LEN} of A-Za-z0-9_-, starting alphanumeric)"
            ));
        }
        if self.reserved.iter().any(|r| r == tenant) {
            return Err(format!(
                "tenant id {tenant:?} is reserved and cannot be reached through a root token"
            ));
        }
        // The tenant id must not be the token's own digest-preimage: a root token that IS a tenant id
        // is the legacy model this type exists to end.
        if ct_eq(&digest, &sha256(tenant.as_bytes())) {
            return Err(format!("the root token for tenant {tenant:?} equals the tenant id: tenants are not secrets"));
        }
        if self.entries.iter().any(|(d, _)| ct_eq(d, &digest)) {
            return Err("the same root token is configured twice".into());
        }
        self.entries.push((digest, tenant.to_string()));
        Ok(())
    }

    /// Parse `tenant-id sha256:<64 hex>` lines (blank lines and `#` comments allowed).
    pub fn parse(text: &str, reserved: &[String]) -> Result<TenantRoots, String> {
        let mut roots = TenantRoots::new().with_reserved(reserved.iter().cloned());
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let (Some(tenant), Some(spec), None) = (parts.next(), parts.next(), parts.next())
            else {
                return Err(format!(
                    "roots file line {}: expected `<tenant-id> sha256:<hex>`",
                    n + 1
                ));
            };
            let digest = spec
                .strip_prefix("sha256:")
                .and_then(parse_digest_hex)
                .ok_or_else(|| {
                    format!(
                        "roots file line {}: expected `sha256:` followed by 64 hex digits",
                        n + 1
                    )
                })?;
            roots
                .add_digest(tenant, digest)
                .map_err(|e| format!("roots file line {}: {e}", n + 1))?;
        }
        Ok(roots)
    }

    /// Read a roots file: a regular file, owner-only (`0600`), at most 64 KiB, in the [`Self::parse`]
    /// format. It holds only digests, but its permissions are checked anyway (it decides who is a root).
    pub fn from_file(path: &Path, reserved: &[String]) -> Result<TenantRoots, String> {
        let file = std::fs::File::open(path)
            .map_err(|e| format!("cannot open roots file {}: {e}", path.display()))?;
        let md = file
            .metadata()
            .map_err(|e| format!("cannot stat roots file: {e}"))?;
        if !md.is_file() {
            return Err("the roots file is not a regular file".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if md.permissions().mode() & 0o077 != 0 {
                return Err(format!(
                    "the roots file {} must be mode 0600 (owner only)",
                    path.display()
                ));
            }
        }
        let mut raw = String::new();
        file.take(65 * 1024)
            .read_to_string(&mut raw)
            .map_err(|e| format!("cannot read roots file: {e}"))?;
        if raw.len() > 64 * 1024 {
            return Err("the roots file is larger than 64 KiB".into());
        }
        TenantRoots::parse(&raw, reserved)
    }

    /// The tenant the presented token is a root of. Constant time: the token is hashed and compared
    /// against EVERY configured digest with no early exit, so neither the token's content nor which
    /// root (if any) matched is visible in timing.
    #[must_use]
    pub fn authenticate(&self, presented: Option<&str>) -> Option<&str> {
        let d = sha256(presented.unwrap_or("").as_bytes());
        let mut hit: Option<&str> = None;
        for (digest, tenant) in &self.entries {
            if ct_eq(digest, &d) {
                hit = Some(tenant.as_str());
            }
        }
        hit
    }

    /// Does `candidate` hash to a configured root token? Used to detect a root token that was stored as a
    /// tenant coordinate (the legacy model).
    #[must_use]
    pub fn is_root_coordinate(&self, candidate: &str) -> bool {
        let d = sha256(candidate.as_bytes());
        self.entries
            .iter()
            .fold(false, |acc, (digest, _)| acc | ct_eq(digest, &d))
    }

    /// Does `digest` equal a configured root token's digest?
    #[must_use]
    pub fn has_digest(&self, digest: &[u8; 32]) -> bool {
        self.entries
            .iter()
            .fold(false, |acc, (d, _)| acc | ct_eq(d, digest))
    }

    /// Number of configured roots.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No roots configured?
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The distinct tenant ids that have a root.
    #[must_use]
    pub fn tenants(&self) -> Vec<&str> {
        let mut t: Vec<&str> = self.entries.iter().map(|(_, t)| t.as_str()).collect();
        t.sort_unstable();
        t.dedup();
        t
    }
}

fn parse_digest_hex(h: &str) -> Option<[u8; 32]> {
    if h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// Refuse to serve a store that still holds a configured root token as a tenant coordinate (the legacy
/// model), or that is half-way through a tenant migration. The error names collections and counts and
/// the tenant id the matching root maps to — never the token. See [`crate::tenant`] and
/// `kleis migrate-tenant`.
pub fn refuse_legacy_store(store: &CredentialStore, roots: &TenantRoots) -> Result<(), String> {
    let pending = store.pending_tenant_migrations();
    if !pending.is_empty() {
        return Err(format!(
            "the store is half-way through {} tenant migration(s); re-run `kleis migrate-tenant` with the same \
             arguments to finish it before serving",
            pending.len()
        ));
    }
    let hits = store.scan_tenant_coordinates(&|c| roots.is_root_coordinate(c));
    if hits.is_empty() {
        return Ok(());
    }
    let detail: Vec<String> = hits.iter().map(|(c, n)| format!("{c}={n}")).collect();
    Err(format!(
        "the store holds a configured root token as a tenant coordinate ({}): it was written when the root token \
         doubled as the tenant, so the secret is a storage key and was echoed in responses. Refusing to serve. \
         Run `kleis migrate-tenant <dir> <legacy-token-file> <tenant-id>` and then ROTATE that root token (the \
         audit chain keeps the old value and cannot be rewritten).",
        detail.join(", ")
    ))
}

// ── keys.resolve: the platform-internal "which tenant owns this key?" ───────────────────────────────

/// Largest `keys.resolve` request body, and the bounds on what it may name. The caller is trusted, but
/// it forwards attacker-chosen key material, so everything is bounded before it is parsed or compared.
const RESOLVE_MAX_BODY: usize = 4096;
const RESOLVE_MAX_KEY: usize = 512;
const RESOLVE_MAX_SCOPES: usize = 16;
const RESOLVE_MAX_SCOPE_LEN: usize = 128;
/// The failure-count window, in seconds.
const RESOLVE_WINDOW_SECS: u64 = 60;
/// A service token shorter than this is refused at configuration time (32 random bytes hex-encoded
/// is 64; this floor only stops a typo, it is not a strength recommendation).
pub const MIN_SERVICE_TOKEN_LEN: usize = 32;
/// Default budget of NOT_FOUND answers per window; see [`ResolveGate`].
pub const DEFAULT_RESOLVE_UNKNOWN_PER_MINUTE: u32 = 300;

/// The platform service token that gates `keys.resolve`, plus the enumeration brake. It is separate
/// from every tenant root: a tenant root does not open this route and this token opens nothing else.
///
/// Only the SHA-256 of the token is kept and the comparison is constant time over the fixed-length
/// digests (so neither content nor length leaks through timing). `ResolveGate::disabled()` (the
/// default of [`handle`]) makes the route answer exactly like an unknown route (404).
///
/// **Enumeration brake.** A key is 128 random bits, so guessing is hopeless, but the route is an
/// oracle for "is this string a key" and a front-end forwards attacker input to it. Per window of
/// 60 s the gate admits at most `unknown_per_minute` NOT_FOUND answers (a counter in this process;
/// it is not persisted and resets on restart); further unknown keys get 429 `RESOLVE_THROTTLED`
/// instead of a verdict. A key that exists is ALWAYS answered (valid or with its reason), so a flood
/// of guesses cannot lock real customers out; and the throttle reveals nothing, since it answers
/// only keys that were not found. Failed service-token attempts are not throttled (they would
/// let a stranger lock the platform's own caller out); the token is high-entropy and the listener
/// is loopback-only.
pub struct ResolveGate {
    token_digest: Option<[u8; 32]>,
    unknown_per_minute: u32,
    window: u64,
    unknown_seen: u32,
}

impl std::fmt::Debug for ResolveGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolveGate")
            .field("enabled", &self.token_digest.is_some())
            .field("unknown_per_minute", &self.unknown_per_minute)
            .finish_non_exhaustive()
    }
}

impl ResolveGate {
    /// The route is off (404), as it is for every caller of plain [`handle`].
    #[must_use]
    pub fn disabled() -> ResolveGate {
        ResolveGate {
            token_digest: None,
            unknown_per_minute: 0,
            window: 0,
            unknown_seen: 0,
        }
    }

    /// Enable the route behind `token` (at least [`MIN_SERVICE_TOKEN_LEN`] printable ASCII bytes, no
    /// spaces) with a budget of `unknown_per_minute` NOT_FOUND answers per minute.
    pub fn new(token: &str, unknown_per_minute: u32) -> Result<ResolveGate, String> {
        validate_secret_token("the service token", token)?;
        Ok(ResolveGate {
            token_digest: Some(sha256(token.as_bytes())),
            unknown_per_minute,
            window: 0,
            unknown_seen: 0,
        })
    }

    /// Read the token from `path`: a regular file, owner-only (mode `0600`; any group/other bit is
    /// refused), at most 1 KiB, one trailing newline tolerated. The error never contains the token.
    pub fn from_file(path: &Path, unknown_per_minute: u32) -> Result<ResolveGate, String> {
        ResolveGate::new(
            &read_secret_file(path, "service token")?,
            unknown_per_minute,
        )
    }

    /// Is the route on?
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.token_digest.is_some()
    }

    /// Does `other` equal the service token (constant time)? Used at startup to refuse a deployment
    /// that reuses a tenant root token as the service token.
    #[must_use]
    pub fn token_equals(&self, other: &str) -> bool {
        self.token_digest
            .is_some_and(|d| ct_eq(&d, &sha256(other.as_bytes())))
    }

    /// SHA-256 of the token (`None` when disabled), for startup cross-checks between credentials.
    #[must_use]
    pub fn token_digest(&self) -> Option<[u8; 32]> {
        self.token_digest
    }

    /// Admit one more NOT_FOUND answer in the current window? `false` once the budget is spent.
    fn admit_unknown(&mut self, now: u64) -> bool {
        let window = now / RESOLVE_WINDOW_SECS;
        if window != self.window {
            self.window = window;
            self.unknown_seen = 0;
        }
        if self.unknown_seen >= self.unknown_per_minute {
            return false;
        }
        self.unknown_seen += 1;
        true
    }
}

/// The scopes `keys.resolve` is asked to check: absent or `null` means none; otherwise an array of at
/// most [`RESOLVE_MAX_SCOPES`] non-empty strings. Anything else is rejected rather than ignored,
/// because silently dropping an entry would weaken the check the caller asked for.
fn resolve_scopes(body: &Json) -> Option<Vec<String>> {
    match body.get("scopes") {
        None | Some(Json::Null) => Some(Vec::new()),
        Some(Json::Arr(items)) if items.len() <= RESOLVE_MAX_SCOPES => items
            .iter()
            .map(|i| match i.as_str() {
                Some(s) if !s.is_empty() && s.len() <= RESOLVE_MAX_SCOPE_LEN => Some(s.to_string()),
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

/// `POST /v1/keys.resolve` — see [`ResolveGate`] and the README. Order: route enabled → service token
/// → body size → shape → lookup (`verify_detailed`, so revocation/expiry/quarantine/account-active/
/// epoch rules are exactly `verifyKey`'s) → scopes → the per-key rate limit. The tenant in the answer
/// is the one stored on the key; the request names none (a `tenant` field in it is ignored).
fn resolve_key(
    store: &mut CredentialStore,
    gate: &mut ResolveGate,
    req: &Request,
    now: u64,
) -> Response {
    let Some(digest) = gate.token_digest else {
        return Response::err(404, "no route");
    };
    if !ct_eq(&digest, &sha256(req.bearer().unwrap_or("").as_bytes())) {
        return Response::err(401, "unauthorized");
    }
    if req.body.len() > RESOLVE_MAX_BODY {
        return Response::err(413, "request too large");
    }
    let bad = || Response::err(400, "bad request");
    let Some(body) = req.json().filter(|b| matches!(b, Json::Obj(_))) else {
        return bad();
    };
    let key = match body.get("key").and_then(Json::as_str) {
        Some(k) if !k.is_empty() && k.len() <= RESOLVE_MAX_KEY => k,
        _ => return bad(),
    };
    let Some(scopes) = resolve_scopes(&body) else {
        return bad();
    };
    let meta = match store.verify_detailed(key, now) {
        KeyCheck::Valid(m) => m,
        KeyCheck::Unknown => {
            if !gate.admit_unknown(now) {
                let retry = RESOLVE_WINDOW_SECS - now % RESOLVE_WINDOW_SECS;
                return denied(
                    429,
                    "RESOLVE_THROTTLED",
                    vec![("retryAfter", Json::Num(retry as f64))],
                );
            }
            return denied(200, KeyCheck::Unknown.code(), vec![]);
        }
        other => return denied(200, other.code(), vec![]),
    };
    let epoch = Json::Num(store.epoch() as f64);
    let tenant = ("tenant", Json::Str(meta.tenant.clone()));
    if let Some(d) = scope_denial(store, &meta, &scopes, &epoch, vec![tenant.clone()]) {
        return d;
    }
    let ratelimit = match consume_rate_limit(store, &meta, now, &epoch) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    Response::ok(obj(vec![
        ("valid", Json::Bool(true)),
        tenant,
        ("keyId", Json::Str(meta.id.clone())),
        ("ownerId", Json::Str(meta.owner.clone())),
        ("ownerSub", Json::Str(meta.owner_sub.clone())),
        ("name", Json::Str(meta.name.clone())),
        ("scopes", scopes_json(&meta.scopes)),
        (
            "expires",
            meta.expires
                .map(|e| Json::Num(e as f64 * 1000.0))
                .unwrap_or(Json::Null),
        ),
        ("ratelimit", ratelimit),
        ("epoch", epoch),
    ]))
}

// ── key administration: keys.issue / keys.list / keys.revoke ────────────────────────────────────────

/// Largest key-administration request body, and the bounds on what it may name.
const ADMIN_MAX_BODY: usize = 8192;
const ADMIN_MAX_NAME: usize = 64;
const ADMIN_MAX_OWNER: usize = 128;
const ADMIN_MAX_SCOPES: usize = 16;
const ADMIN_MAX_ISSUER_SCOPES: usize = 64;
const ADMIN_MAX_SCOPE_LEN: usize = 128;
const ADMIN_MAX_SUB: usize = 256;
/// Longest key lifetime `keys.issue` accepts, in seconds (10 years).
const ADMIN_MAX_TTL: u64 = 315_360_000;
const ADMIN_MAX_RATE_TOKENS: u64 = 1_000_000;
/// Most keys `keys.list` returns.
const ADMIN_MAX_LIST: usize = 1000;

/// What `keys.issue` refuses regardless of who asks.
#[derive(Debug, Clone)]
pub struct IssuePolicy {
    /// Tenant ids no key may be issued under (internal tenants).
    pub reserved_tenants: Vec<String>,
    /// Scopes that can never be put on a key (exact match), even if the issuer holds them — e.g. a
    /// scope that is human-only by design.
    pub denied_scopes: Vec<String>,
    /// Active (unrevoked) keys a tenant may hold; the next `keys.issue` is `409 TENANT_KEY_LIMIT`.
    pub max_keys_per_tenant: usize,
    /// Issuances admitted per 60 s window across the whole gate; the next is `429 ISSUE_THROTTLED`. This
    /// bounds the fsync load of a runaway or compromised caller; it is per process and resets on restart.
    pub max_per_minute: u32,
}

impl Default for IssuePolicy {
    fn default() -> Self {
        IssuePolicy {
            reserved_tenants: Vec::new(),
            denied_scopes: Vec::new(),
            max_keys_per_tenant: 500,
            max_per_minute: 120,
        }
    }
}

/// The service token that gates the key-administration family (`keys.issue`, `keys.list`,
/// `keys.revoke`), plus its [`IssuePolicy`]. Distinct from every tenant root AND from the `keys.resolve`
/// token: a leaked resolve token (the read-only, edge-facing one) cannot mint keys. Only its SHA-256 is
/// kept; the comparison is constant time. [`IssueGate::disabled`] (the default) makes the routes answer
/// exactly like an unknown route (404).
pub struct IssueGate {
    token_digest: Option<[u8; 32]>,
    policy: IssuePolicy,
    window: u64,
    seen: u32,
}

impl std::fmt::Debug for IssueGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssueGate")
            .field("enabled", &self.token_digest.is_some())
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl IssueGate {
    /// The routes are off (404).
    #[must_use]
    pub fn disabled() -> IssueGate {
        IssueGate {
            token_digest: None,
            policy: IssuePolicy::default(),
            window: 0,
            seen: 0,
        }
    }

    /// Enable the routes behind `token` (32+ printable ASCII bytes, no spaces).
    pub fn new(token: &str, policy: IssuePolicy) -> Result<IssueGate, String> {
        validate_secret_token("the key-administration token", token)?;
        Ok(IssueGate {
            token_digest: Some(sha256(token.as_bytes())),
            policy,
            window: 0,
            seen: 0,
        })
    }

    /// Read the token from an owner-only (`0600`) file; see [`ResolveGate::from_file`].
    pub fn from_file(path: &Path, policy: IssuePolicy) -> Result<IssueGate, String> {
        IssueGate::new(&read_secret_file(path, "key-administration token")?, policy)
    }

    /// Are the routes on?
    #[must_use]
    pub fn enabled(&self) -> bool {
        self.token_digest.is_some()
    }

    /// SHA-256 of the token (`None` when disabled), for startup cross-checks between credentials.
    #[must_use]
    pub fn token_digest(&self) -> Option<[u8; 32]> {
        self.token_digest
    }

    fn admit(&mut self, now: u64) -> bool {
        let window = now / RESOLVE_WINDOW_SECS;
        if window != self.window {
            self.window = window;
            self.seen = 0;
        }
        if self.seen >= self.policy.max_per_minute {
            return false;
        }
        self.seen += 1;
        true
    }
}

/// Every platform-internal route's gate. [`ServiceGates::disabled`] makes [`handle_with`] equal [`handle`].
#[derive(Debug)]
pub struct ServiceGates {
    pub resolve: ResolveGate,
    pub issue: IssueGate,
}

impl ServiceGates {
    /// All platform-internal routes off.
    #[must_use]
    pub fn disabled() -> ServiceGates {
        ServiceGates {
            resolve: ResolveGate::disabled(),
            issue: IssueGate::disabled(),
        }
    }
}

/// A strict string array: every element must be a string of 1..=`max_len` bytes with no control
/// character, at most `max` of them. `None` on any violation — a dropped element would silently weaken a
/// privilege check, so nothing is dropped.
fn strict_strings(v: Option<&Json>, max: usize, max_len: usize) -> Option<Vec<String>> {
    match v {
        None | Some(Json::Null) => Some(Vec::new()),
        Some(Json::Arr(items)) if items.len() <= max => items
            .iter()
            .map(|i| match i.as_str() {
                Some(s)
                    if !s.is_empty() && s.len() <= max_len && !s.chars().any(char::is_control) =>
                {
                    Some(s.to_string())
                }
                _ => None,
            })
            .collect(),
        _ => None,
    }
}

fn admin_error(status: u16, error: &str, code: &str, extra: Vec<(&str, Json)>) -> Response {
    let mut fields = vec![
        ("error", Json::Str(error.into())),
        ("code", Json::Str(code.into())),
    ];
    fields.extend(extra);
    Response::json(status, obj(fields))
}

/// Gate a key-administration request: route enabled → service token → throttle → body size → JSON
/// object. `Ok(body)` is the parsed request.
fn admin_open(gate: &mut IssueGate, req: &Request, now: u64) -> Result<Json, Response> {
    let Some(digest) = gate.token_digest else {
        return Err(Response::err(404, "no route"));
    };
    if !ct_eq(&digest, &sha256(req.bearer().unwrap_or("").as_bytes())) {
        return Err(Response::err(401, "unauthorized"));
    }
    if !gate.admit(now) {
        let retry = RESOLVE_WINDOW_SECS - now % RESOLVE_WINDOW_SECS;
        return Err(admin_error(
            429,
            "throttled",
            "ISSUE_THROTTLED",
            vec![("retryAfter", Json::Num(retry as f64))],
        ));
    }
    if req.body.len() > ADMIN_MAX_BODY {
        return Err(Response::err(413, "request too large"));
    }
    req.json()
        .filter(|b| matches!(b, Json::Obj(_)))
        .ok_or_else(|| Response::err(400, "bad request"))
}

/// The explicit tenant of an administration request, validated and not reserved.
fn admin_tenant<'a>(gate: &IssueGate, body: &'a Json) -> Result<&'a str, Response> {
    match body.get("tenant").and_then(Json::as_str) {
        Some(t) if valid_tenant_id(t) && !gate.policy.reserved_tenants.iter().any(|r| r == t) => {
            Ok(t)
        }
        _ => Err(admin_error(
            400,
            "a valid, non-reserved `tenant` id is required",
            "BAD_TENANT",
            vec![],
        )),
    }
}

/// `POST /v1/keys.issue` — mint a key under an EXPLICIT tenant id on behalf of an issuing principal.
///
/// ```json
/// {"tenant":"acme","ownerId":"acme","ownerSub":"logto:u1","name":"ci","ttl":3600,
///  "scopes":["events.read"],"issuer":{"sub":"logto:u1","scopes":["events.read","events.write"]},
///  "ratelimit":{"tokens":100,"refillInterval":60}}
/// ```
///
/// **Issuer privilege.** A key can never carry a scope its issuer does not hold: every requested scope
/// must be in `issuer.scopes` (exact match, no wildcards, nothing dropped or normalised), otherwise
/// `403 SCOPE_NOT_HELD` naming the offending scopes and nothing is created. Scopes in the policy's
/// `denied_scopes` are refused (`403 SCOPE_NOT_GRANTABLE`) even if the issuer holds them. The caller
/// (the portal) supplies `issuer.scopes` from its own authenticated session; kleis enforces the subset
/// rule so that no other caller of this route can mint beyond what it asserts, and any later change of
/// how the caller derives scopes cannot remove the check.
fn issue_key(
    store: &mut CredentialStore,
    gate: &mut IssueGate,
    req: &Request,
    now: u64,
) -> Response {
    let body = match admin_open(gate, req, now) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let tenant = match admin_tenant(gate, &body) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let bad = |what: &str| admin_error(400, what, "BAD_REQUEST", vec![]);
    let text = |k: &str, max: usize| -> Result<Option<&str>, ()> {
        match body.get(k) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::Str(s))
                if !s.is_empty()
                    && s.len() <= max
                    && !s.chars().any(|c| c.is_control() || c == '|') =>
            {
                Ok(Some(s.as_str()))
            }
            _ => Err(()),
        }
    };
    let Ok(Some(name)) = text("name", ADMIN_MAX_NAME) else {
        return bad("`name` is required (1..=64 bytes)");
    };
    let Ok(owner) = text("ownerId", ADMIN_MAX_OWNER) else {
        return bad("`ownerId` is malformed");
    };
    let owner = owner.unwrap_or(tenant);
    let Ok(owner_sub) = text("ownerSub", ADMIN_MAX_OWNER) else {
        return bad("`ownerSub` is malformed");
    };
    let ttl = match body.get("ttl") {
        None | Some(Json::Null) => None,
        Some(v) => match v.as_u64() {
            Some(t) if (1..=ADMIN_MAX_TTL).contains(&t) => Some(t),
            _ => return bad("`ttl` must be 1..=315360000 seconds"),
        },
    };
    let Some(mut scopes) =
        strict_strings(body.get("scopes"), ADMIN_MAX_SCOPES, ADMIN_MAX_SCOPE_LEN)
    else {
        return bad("`scopes` must be at most 16 non-empty strings");
    };
    if scopes.iter().any(|s| s.contains(',')) {
        return bad("a scope may not contain ','");
    }
    scopes.sort();
    scopes.dedup();
    let Some(issuer) = body.get("issuer").filter(|i| matches!(i, Json::Obj(_))) else {
        return bad(
            "`issuer` ({sub, scopes}) is required: a key is always minted on behalf of a principal",
        );
    };
    let issuer_sub = match issuer.get("sub").and_then(Json::as_str) {
        Some(s)
            if !s.is_empty() && s.len() <= ADMIN_MAX_SUB && !s.chars().any(char::is_control) =>
        {
            s
        }
        _ => return bad("`issuer.sub` is required"),
    };
    let Some(issuer_scopes) = strict_strings(
        issuer.get("scopes"),
        ADMIN_MAX_ISSUER_SCOPES,
        ADMIN_MAX_SCOPE_LEN,
    ) else {
        return bad("`issuer.scopes` must be at most 64 non-empty strings");
    };
    let rate_limit = match body.get("ratelimit").or_else(|| body.get("rateLimit")) {
        None | Some(Json::Null) => None,
        Some(v) => match rate_limit(Some(v)) {
            Some(r) if r.tokens >= 1 && u64::from(r.tokens) <= ADMIN_MAX_RATE_TOKENS => Some(r),
            _ => return bad("`ratelimit.tokens` must be 1..=1000000"),
        },
    };

    // The privilege rule. Exact, total, evaluated before anything is written.
    let not_held: Vec<Json> = scopes
        .iter()
        .filter(|s| !issuer_scopes.contains(s))
        .cloned()
        .map(Json::Str)
        .collect();
    if !not_held.is_empty() {
        return admin_error(
            403,
            "scope-not-held",
            "SCOPE_NOT_HELD",
            vec![
                ("scopes", Json::Arr(not_held)),
                ("issuer", Json::Str(issuer_sub.into())),
            ],
        );
    }
    let denied: Vec<Json> = scopes
        .iter()
        .filter(|s| gate.policy.denied_scopes.contains(s))
        .cloned()
        .map(Json::Str)
        .collect();
    if !denied.is_empty() {
        return admin_error(
            403,
            "scope-not-grantable",
            "SCOPE_NOT_GRANTABLE",
            vec![("scopes", Json::Arr(denied))],
        );
    }
    if store.list_keys(tenant, None).len() >= gate.policy.max_keys_per_tenant {
        return admin_error(409, "tenant key limit reached", "TENANT_KEY_LIMIT", vec![]);
    }
    let key_meta = CreateKeyMeta {
        owner_sub: owner_sub.unwrap_or(issuer_sub).to_string(),
        scopes: scopes.clone(),
        rate_limit,
        account_bound: matches!(body.get("accountBound"), Some(Json::Bool(true))),
    };
    match store.create_with_meta(tenant, owner, name, ttl, now, key_meta) {
        Ok(nk) => Response::ok(obj(vec![
            ("key", Json::Str(nk.key)),
            ("keyId", Json::Str(nk.id)),
            ("tenant", Json::Str(tenant.into())),
            ("scopes", scopes_json(&scopes)),
            (
                "expires",
                ttl.map(|t| Json::Num((now + t) as f64 * 1000.0))
                    .unwrap_or(Json::Null),
            ),
        ])),
        Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => bad(&e.to_string()),
        Err(e) => Response::err(503, &e.to_string()),
    }
}

/// `POST /v1/keys.list` — the tenant's unrevoked keys (never the key material), optionally narrowed by
/// `ownerId`; at most 1000.
fn list_issued(
    store: &mut CredentialStore,
    gate: &mut IssueGate,
    req: &Request,
    now: u64,
) -> Response {
    let body = match admin_open(gate, req, now) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let tenant = match admin_tenant(gate, &body) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let owner = body.get("ownerId").and_then(Json::as_str);
    let keys: Vec<Json> = store
        .list_keys(tenant, owner)
        .iter()
        .take(ADMIN_MAX_LIST)
        .map(key_json)
        .collect();
    Response::ok(obj(vec![
        ("keys", Json::Arr(keys)),
        ("tenant", Json::Str(tenant.into())),
    ]))
}

/// `POST /v1/keys.revoke` — revoke `keyId` within the explicit tenant (a key id of another tenant is
/// `404`, exactly like an unknown id).
fn revoke_issued(
    store: &mut CredentialStore,
    gate: &mut IssueGate,
    req: &Request,
    now: u64,
) -> Response {
    let body = match admin_open(gate, req, now) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let tenant = match admin_tenant(gate, &body) {
        Ok(t) => t,
        Err(r) => return r,
    };
    let Some(id) = body
        .get("keyId")
        .and_then(Json::as_str)
        .filter(|i| !i.is_empty() && i.len() <= 64)
    else {
        return admin_error(400, "keyId required", "BAD_REQUEST", vec![]);
    };
    match store.revoke(tenant, id) {
        Ok(true) => Response::ok(obj(vec![("revoked", Json::Bool(true))])),
        Ok(false) => Response::err(404, "key not found"),
        Err(e) => Response::err(503, &e.to_string()),
    }
}

/// Read one HTTP/1.1 request from `r` into memory: until the header block is complete and
/// `Content-Length` bytes of body have arrived (a client may send headers and body in separate
/// segments), never more than `max` bytes in total. `Ok(None)` when the request is malformed,
/// declares more than `max`, or the peer closes early; read errors (including a read timeout set
/// on the socket) are returned. Chunked bodies are not supported (their framing reaches the JSON
/// parser, which refuses it).
pub fn read_request<R: Read>(r: &mut R, max: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(split) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..split]);
            let want = head
                .split("\r\n")
                .skip(1)
                .filter_map(|l| l.split_once(':'))
                .filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                .map(|(_, v)| v.trim().parse::<usize>())
                .next();
            let want = match want {
                None => 0,
                Some(Ok(n)) => n,
                Some(Err(_)) => return Ok(None),
            };
            let total = match (split + 4).checked_add(want) {
                Some(t) if t <= max => t,
                _ => return Ok(None),
            };
            if buf.len() >= total {
                buf.truncate(total);
                return Ok(Some(buf));
            }
        } else if buf.len() >= max {
            return Ok(None);
        }
        let n = r.read(&mut chunk)?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

/// [`handle`] plus the platform-internal routes, each behind its own gate in `gates`:
/// `POST /v1/keys.resolve` and the key-administration family `keys.issue` · `keys.list` ·
/// `keys.revoke`. With [`ServiceGates::disabled`] this is exactly [`handle`] (those routes are 404, like
/// any unknown path).
pub fn handle_with(
    store: &mut CredentialStore,
    roots: &TenantRoots,
    gates: &mut ServiceGates,
    req: &Request,
    now: u64,
) -> Response {
    if req.method == "POST" {
        match req.path.as_str() {
            "/v1/keys.resolve" => return resolve_key(store, &mut gates.resolve, req, now),
            "/v1/keys.issue" => return issue_key(store, &mut gates.issue, req, now),
            "/v1/keys.list" => return list_issued(store, &mut gates.issue, req, now),
            "/v1/keys.revoke" => return revoke_issued(store, &mut gates.issue, req, now),
            _ => {}
        }
    }
    handle(store, roots, req, now)
}

/// The router — Request → Response over the credential store. The tenant is NOT the token: the
/// presented root token (Unkey Bearer / Vault X-Vault-Token) is authenticated against `roots`
/// ([`TenantRoots::authenticate`], constant time) and yields the non-secret tenant id every operation
/// is scoped to. `now` is the current time (passed, never read).
pub fn handle(
    store: &mut CredentialStore,
    roots: &TenantRoots,
    req: &Request,
    now: u64,
) -> Response {
    let m = req.method.as_str();
    let p = req.path.as_str();
    let unauthorized = || Response::err(401, "unauthorized");
    match (m, p) {
        // ── Unkey ────────────────────────────────────────────────────────────────────────────────
        ("POST", "/v1/keys.createKey") => {
            let Some(tenant) = roots.authenticate(req.bearer()) else {
                return unauthorized();
            };
            let body = req.json().unwrap_or(Json::Null);
            let owner = body.get("ownerId").and_then(Json::as_str).unwrap_or("");
            let name = body.get("name").and_then(Json::as_str).unwrap_or("");
            let ttl = body.get("ttl").and_then(Json::as_u64);
            let null_meta = Json::Null;
            let meta = body.get("meta").unwrap_or(&null_meta);
            let key_meta = CreateKeyMeta {
                owner_sub: meta
                    .get("ownerSub")
                    .and_then(Json::as_str)
                    .unwrap_or(owner)
                    .to_string(),
                scopes: string_array(meta.get("scopes").or_else(|| meta.get("scope"))),
                rate_limit: rate_limit(body.get("ratelimit").or_else(|| body.get("rateLimit"))),
                account_bound: matches!(meta.get("accountBound"), Some(Json::Bool(true))),
            };
            match store.create_with_meta(tenant, owner, name, ttl, now, key_meta) {
                Ok(nk) => Response::ok(obj(vec![
                    ("key", Json::Str(nk.key)),
                    ("keyId", Json::Str(nk.id)),
                ])),
                Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                    Response::err(400, &e.to_string())
                }
                Err(e) => Response::err(503, &e.to_string()),
            }
        }
        ("POST", "/v1/keys.listKeys") | ("POST", "/v1/apis.listKeys") => {
            let Some(tenant) = roots.authenticate(req.bearer()) else {
                return unauthorized();
            };
            let body = req.json().unwrap_or(Json::Null);
            let owner = body.get("ownerId").and_then(Json::as_str);
            let keys = store
                .list_keys(tenant, owner)
                .iter()
                .map(key_json)
                .collect();
            Response::ok(obj(vec![("keys", Json::Arr(keys)), ("cursor", Json::Null)]))
        }
        ("POST", "/v1/keys.verifyKey") => {
            let Some(tenant) = roots.authenticate(req.bearer()) else {
                return unauthorized();
            };
            verify_key(store, tenant, req, now)
        }
        ("GET", "/v1/sys/kleis-status") => {
            if roots.authenticate(req.bearer()).is_none() {
                return unauthorized();
            }
            let st = store.anchor_status();
            Response::ok(obj(vec![
                ("epoch", Json::Num(st.store_epoch as f64)),
                (
                    "platformGeneration",
                    Json::Num(store.platform_generation() as f64),
                ),
                ("anchorConfigured", Json::Bool(st.configured)),
                ("anchorStale", Json::Bool(st.stale)),
                ("anchorLag", Json::Num(st.lag as f64)),
                (
                    "anchoredEpoch",
                    st.anchored_epoch
                        .map(|e| Json::Num(e as f64))
                        .unwrap_or(Json::Null),
                ),
            ]))
        }
        ("POST", "/v1/keys.deleteKey") => {
            let Some(tenant) = roots.authenticate(req.bearer()) else {
                return unauthorized();
            };
            let id = req
                .json()
                .and_then(|b| b.get("keyId").and_then(Json::as_str).map(str::to_string));
            match id {
                Some(id) => match store.revoke(tenant, &id) {
                    Ok(true) => Response::ok(obj(vec![])),
                    Ok(false) => Response::err(404, "key not found"),
                    Err(e) => Response::err(503, &e.to_string()),
                },
                None => Response::err(400, "keyId required"),
            }
        }

        // ── Vault KV v2 ──────────────────────────────────────────────────────────────────────────
        ("GET", "/v1/sys/seal-status") => {
            Response::ok(obj(vec![("sealed", Json::Bool(store.is_sealed()))]))
        }
        ("POST", "/v1/sys/unseal") | ("PUT", "/v1/sys/unseal") => {
            match req
                .json()
                .and_then(|b| b.get("key").and_then(Json::as_str).map(str::to_string))
            {
                // An already-unsealed store keeps its seal: a later (wrong) seed must not be able to
                // replace it and make every subsequent write unreadable. Idempotent, like Vault's.
                Some(_) if !store.is_sealed() => {
                    Response::ok(obj(vec![("sealed", Json::Bool(false))]))
                }
                Some(seed) => {
                    store.unseal(seed.as_bytes());
                    Response::ok(obj(vec![("sealed", Json::Bool(false))]))
                }
                None => Response::err(400, "key required"),
            }
        }
        // Vault KV v2's real LIST shape (`LIST /v1/secret/metadata/{path}` -> `{data:{keys:[...]}}`
        // — the wire's own "unmodified clients connect" goal means this matches Vault's actual
        // list endpoint, not an invented one; a "clear by prefix" is NOT part of real Vault's API
        // either (Vault has no bulk-delete-by-prefix route), so it isn't added here — a caller
        // composes this LIST with the existing per-path DELETE below, same as a real Vault client
        // would. `path` may be empty ("" = every path under the tenant, matching `list_secrets`).
        _ if m == "LIST"
            && (p.starts_with("/v1/secret/metadata/") || p == "/v1/secret/metadata") =>
        {
            let Some(tenant) = roots.authenticate(req.vault_token()) else {
                return unauthorized();
            };
            let prefix = p.strip_prefix("/v1/secret/metadata/").unwrap_or("");
            let subject = req.subject();
            let keys: Vec<Json> = store
                .list_secrets(tenant, prefix)
                .into_iter()
                .filter(|path| subject.is_none_or(|sub| store.can_read(tenant, path, sub)))
                .map(Json::Str)
                .collect();
            Response::ok(obj(vec![("data", obj(vec![("keys", Json::Arr(keys))]))]))
        }
        _ if p.starts_with("/v1/secret/data/") => {
            let Some(tenant) = roots.authenticate(req.vault_token()) else {
                return unauthorized();
            };
            if store.is_sealed() {
                return Response::err(503, "Vault is sealed");
            }
            let path = &p["/v1/secret/data/".len()..];
            match m {
                "POST" | "PUT" => {
                    let data = req
                        .json()
                        .and_then(|b| b.get("data").cloned())
                        .unwrap_or(Json::Obj(vec![]));
                    let ttl = req.json().and_then(|b| b.get("ttl").and_then(Json::as_u64));
                    match store.put_secret(tenant, path, data.to_string().as_bytes(), ttl, now) {
                        Ok(true) => Response::ok(obj(vec![(
                            "data",
                            obj(vec![("version", Json::Num(1.0))]),
                        )])),
                        Ok(false) => Response::err(503, "Vault is sealed"),
                        Err(e) => Response::err(503, &e.to_string()),
                    }
                }
                "GET" => match store.get_secret(tenant, path, now) {
                    // A named subject must hold secret:{path}#read; an empty subject header is not
                    // "no subject" — it is denied. Checked before the value is even decrypted-and-returned.
                    _ if req.subject().is_some_and(|sub| {
                        sub.is_empty() || !store.can_read(tenant, path, sub)
                    }) =>
                    {
                        Response::err(403, "forbidden")
                    }
                    Some(bytes) => {
                        let inner = String::from_utf8_lossy(&bytes);
                        let data = parse(&inner).unwrap_or(Json::Obj(vec![]));
                        Response::ok(obj(vec![("data", obj(vec![("data", data)]))]))
                    }
                    None => Response::err(404, "not found"),
                },
                "DELETE" => match store.delete_secret(tenant, path) {
                    Ok(()) => Response {
                        status: 204,
                        body: String::new(),
                    },
                    Err(e) => Response::err(503, &e.to_string()),
                },
                _ => Response::err(400, "method not allowed"),
            }
        }
        _ => Response::err(404, "no route"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    const ROOT: &str = "root-token-0123456789abcdef0123456789abcdef";

    fn roots() -> TenantRoots {
        TenantRoots::single("acme", ROOT).unwrap()
    }

    fn store(name: &str) -> CredentialStore {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(name);
        let _ = std::fs::remove_dir_all(&p);
        CredentialStore::open(&p).unwrap()
    }

    fn req(method: &str, path: &str, auth: Option<(&str, &str)>, body: &str) -> Request {
        let mut headers = vec![];
        if let Some((h, v)) = auth {
            headers.push((h.to_string(), v.to_string()));
        }
        Request {
            method: method.into(),
            path: path.into(),
            headers,
            body: body.into(),
        }
    }

    #[test]
    fn unkey_create_then_verify() {
        let mut s = store("wire_unkey");
        // wrong root → 401
        let bad = handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/keys.createKey",
                Some(("Authorization", "Bearer nope")),
                "{}",
            ),
            0,
        );
        assert_eq!(bad.status, 401);
        // create
        let r = handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/keys.createKey",
                Some(("Authorization", &format!("Bearer {ROOT}"))),
                r#"{"ownerId":"acme","name":"ci"}"#,
            ),
            0,
        );
        assert_eq!(r.status, 200);
        let key = parse(&r.body)
            .unwrap()
            .get("key")
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();
        // verify the issued key
        let v = handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/keys.verifyKey",
                Some(("Authorization", &format!("Bearer {ROOT}"))),
                &format!(r#"{{"key":"{key}"}}"#),
            ),
            0,
        );
        assert_eq!(
            parse(&v.body).unwrap().get("valid"),
            Some(&Json::Bool(true))
        );
        // a bogus key → valid:false
        let v2 = handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/keys.verifyKey",
                Some(("Authorization", &format!("Bearer {ROOT}"))),
                r#"{"key":"tc_bogus"}"#,
            ),
            0,
        );
        assert_eq!(
            parse(&v2.body).unwrap().get("valid"),
            Some(&Json::Bool(false))
        );
    }

    #[test]
    fn api_key_list_returns_portal_metadata() {
        let mut s = store("wire_key_list");
        let create = handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/keys.createKey",
                Some(("Authorization", &format!("Bearer {ROOT}"))),
                r#"{"ownerId":"tenant-acme","name":"ci","ttl":60,"meta":{"ownerSub":"user-1","scopes":["hosting.deployments:read"]},"ratelimit":{"tokens":100,"refillRate":10,"refillInterval":60}}"#,
            ),
            100,
        );
        assert_eq!(create.status, 200);
        let key_id = parse(&create.body)
            .unwrap()
            .get("keyId")
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();

        handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/keys.createKey",
                Some(("Authorization", &format!("Bearer {ROOT}"))),
                r#"{"ownerId":"tenant-other","name":"ci"}"#,
            ),
            101,
        );

        let listed = handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/keys.listKeys",
                Some(("Authorization", &format!("Bearer {ROOT}"))),
                r#"{"ownerId":"tenant-acme"}"#,
            ),
            100,
        );
        assert_eq!(listed.status, 200);
        let body = parse(&listed.body).unwrap();
        let Json::Arr(keys) = body.get("keys").unwrap().clone() else {
            panic!("keys must be an array")
        };
        assert_eq!(keys.len(), 1);
        assert_eq!(
            keys[0].get("keyId").unwrap().as_str(),
            Some(key_id.as_str())
        );
        assert_eq!(
            keys[0].get("ownerId").unwrap().as_str(),
            Some("tenant-acme")
        );
        let meta = keys[0].get("meta").unwrap();
        assert_eq!(meta.get("ownerSub").unwrap().as_str(), Some("user-1"));
        let Json::Arr(scopes) = meta.get("scopes").unwrap().clone() else {
            panic!("scopes must be an array")
        };
        assert_eq!(scopes[0].as_str(), Some("hosting.deployments:read"));
    }

    #[test]
    fn vault_unseal_put_get() {
        let mut s = store("wire_vault");
        // sealed until unseal
        let st = handle(
            &mut s,
            &roots(),
            &req("GET", "/v1/sys/seal-status", None, ""),
            0,
        );
        assert_eq!(
            parse(&st.body).unwrap().get("sealed"),
            Some(&Json::Bool(true))
        );
        // a put while sealed → 503
        let sealed = handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/secret/data/db",
                Some(("X-Vault-Token", ROOT)),
                r#"{"data":{"pw":"hunter2"}}"#,
            ),
            0,
        );
        assert_eq!(sealed.status, 503);
        // unseal
        handle(
            &mut s,
            &roots(),
            &req("POST", "/v1/sys/unseal", None, r#"{"key":"master-seed"}"#),
            0,
        );
        // put
        let put = handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/secret/data/db",
                Some(("X-Vault-Token", ROOT)),
                r#"{"data":{"pw":"hunter2"}}"#,
            ),
            0,
        );
        assert_eq!(put.status, 200);
        // wrong token → 401
        let bad = handle(
            &mut s,
            &roots(),
            &req(
                "GET",
                "/v1/secret/data/db",
                Some(("X-Vault-Token", "nope")),
                "",
            ),
            0,
        );
        assert_eq!(bad.status, 401);
        // get the secret back (Vault KV v2 shape: data.data.pw)
        let got = handle(
            &mut s,
            &roots(),
            &req(
                "GET",
                "/v1/secret/data/db",
                Some(("X-Vault-Token", ROOT)),
                "",
            ),
            0,
        );
        assert_eq!(got.status, 200);
        let pw = parse(&got.body)
            .unwrap()
            .get("data")
            .unwrap()
            .get("data")
            .unwrap()
            .get("pw")
            .unwrap()
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(pw, "hunter2");
        // missing path → 404
        let miss = handle(
            &mut s,
            &roots(),
            &req(
                "GET",
                "/v1/secret/data/nope",
                Some(("X-Vault-Token", ROOT)),
                "",
            ),
            0,
        );
        assert_eq!(miss.status, 404);
    }

    #[test]
    fn vault_list_matches_real_kv_v2_shape() {
        let mut s = store("wire_vault_list");
        handle(
            &mut s,
            &roots(),
            &req("POST", "/v1/sys/unseal", None, r#"{"key":"m"}"#),
            0,
        );
        handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/secret/data/cache/a",
                Some(("X-Vault-Token", ROOT)),
                r#"{"data":{"v":1}}"#,
            ),
            0,
        );
        handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/secret/data/cache/b",
                Some(("X-Vault-Token", ROOT)),
                r#"{"data":{"v":2}}"#,
            ),
            0,
        );
        handle(
            &mut s,
            &roots(),
            &req(
                "POST",
                "/v1/secret/data/db/pw",
                Some(("X-Vault-Token", ROOT)),
                r#"{"data":{"v":3}}"#,
            ),
            0,
        );

        // wrong token -> 401, same guard every other secret route has
        let bad = handle(
            &mut s,
            &roots(),
            &req(
                "LIST",
                "/v1/secret/metadata/cache/",
                Some(("X-Vault-Token", "nope")),
                "",
            ),
            0,
        );
        assert_eq!(bad.status, 401);

        let listed = handle(
            &mut s,
            &roots(),
            &req(
                "LIST",
                "/v1/secret/metadata/cache/",
                Some(("X-Vault-Token", ROOT)),
                "",
            ),
            0,
        );
        assert_eq!(listed.status, 200);
        let body = parse(&listed.body).unwrap();
        let Json::Arr(keys) = body.get("data").unwrap().get("keys").unwrap().clone() else {
            panic!("keys must be an array")
        };
        let mut keys: Vec<String> = keys
            .into_iter()
            .map(|k| k.as_str().unwrap().to_string())
            .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec!["cache/a", "cache/b"],
            "prefix-scoped, real Vault LIST shape (data.keys)"
        );

        // deleting each listed key then re-listing shows the composition a real client would do
        // for "clear" (Vault has no bulk-delete route either — LIST + per-key DELETE is the pattern)
        for k in &keys {
            let full = format!("/v1/secret/data/{k}");
            let del = handle(
                &mut s,
                &roots(),
                &req("DELETE", &full, Some(("X-Vault-Token", ROOT)), ""),
                0,
            );
            assert_eq!(del.status, 204);
        }
        let after = handle(
            &mut s,
            &roots(),
            &req(
                "LIST",
                "/v1/secret/metadata/cache/",
                Some(("X-Vault-Token", ROOT)),
                "",
            ),
            0,
        );
        let Json::Arr(remaining) = parse(&after.body)
            .unwrap()
            .get("data")
            .unwrap()
            .get("keys")
            .unwrap()
            .clone()
        else {
            panic!()
        };
        assert!(
            remaining.is_empty(),
            "cache/ fully cleared via list+delete composition"
        );
        let db_still_there = handle(
            &mut s,
            &roots(),
            &req(
                "GET",
                "/v1/secret/data/db/pw",
                Some(("X-Vault-Token", ROOT)),
                "",
            ),
            0,
        );
        assert_eq!(
            db_still_there.status, 200,
            "db/pw untouched by clearing cache/"
        );
    }

    #[test]
    fn http_request_parses() {
        let raw = b"POST /v1/keys.verifyKey HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer root\r\nContent-Length: 13\r\n\r\n{\"key\":\"abc\"}";
        let r = Request::parse(raw).unwrap();
        assert_eq!(r.method, "POST");
        assert_eq!(r.path, "/v1/keys.verifyKey");
        assert_eq!(r.bearer(), Some("root"));
        assert_eq!(r.body, r#"{"key":"abc"}"#);
    }
}

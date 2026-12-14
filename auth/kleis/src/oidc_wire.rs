//! **The OIDC provider wire** — discovery / jwks / authorize / token / userinfo, serving the login
//! GUI (our own plain-HTML pages). (feature `oidc`)
//!
//! This is the masquerade: the bridge *resolved* the OIDC routes to web/encoding/cut, and these
//! handlers tie the token face (`oidc::Keystore`) + the account GET (`CredentialStore`) over the
//! authorization-code flow. The GUI is this crate's own.
//! `main.rs`'s `oidc serve` wraps `handle` in a TCP loop.

use crate::oidc::{IdTokenClaims, Keystore};
use crate::wire::Request;
use crate::{CredentialStore, OidcCode};
use serde_json::json;

/// The login page: our own plain-HTML form (no third-party template). Placeholders are filled per
/// request; the OIDC params ride as hidden fields.
const LOGIN_HTML: &str = r#"<!DOCTYPE html>
<html lang="en"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Sign in — __ISSUER__</title>
<style>
body{font-family:system-ui,sans-serif;background:#f5f5f5;margin:0}
main{max-width:22rem;margin:5rem auto;padding:1rem 1.25rem;background:#fff;border:1px solid #ddd;border-radius:6px}
h1{font-size:1.2rem;margin:0 0 1rem}
label{display:block;margin:.7rem 0 .25rem;font-size:.9rem}
input{width:100%;box-sizing:border-box;padding:.45rem;border:1px solid #bbb;border-radius:4px}
button{margin-top:1.1rem;padding:.5rem 1.3rem;border:0;border-radius:4px;background:#0b57d0;color:#fff}
.error{color:#b00020;margin:.6rem 0}
</style></head><body>
<main>
<h1>Sign in to __ISSUER__</h1>
__ERROR__
<form id="login" action="__ACTION__" method="post">
  <input type="hidden" name="client_id" value="__CLIENT__">
  <input type="hidden" name="redirect_uri" value="__REDIRECT__">
  <input type="hidden" name="state" value="__STATE__">
  <input type="hidden" name="nonce" value="__NONCE__">
  <input type="hidden" name="code_challenge" value="__CHALLENGE__">
  <input type="hidden" name="code_challenge_method" value="__METHOD__">
  <label for="username">Username</label>
  <input id="username" name="username" autocomplete="username" autofocus required>
  <label for="password">Password</label>
  <input id="password" name="password" type="password" autocomplete="current-password" required>
  <button type="submit">Sign in</button>
</form>
</main></body></html>"#;

/// An HTTP response (HTML / JSON / 302 redirect).
pub struct OidcResponse {
    pub status: u16,
    pub content_type: &'static str,
    pub body: String,
    pub location: Option<String>,
    pub no_store: bool, // emit Cache-Control: no-store (token endpoint, RFC 6749 §5.1)
}

impl OidcResponse {
    fn html(body: String) -> Self {
        Self {
            status: 200,
            content_type: "text/html; charset=utf-8",
            body,
            location: None,
            no_store: false,
        }
    }
    fn json(status: u16, v: serde_json::Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: v.to_string(),
            location: None,
            no_store: false,
        }
    }
    fn redirect(loc: String) -> Self {
        Self {
            status: 302,
            content_type: "text/plain",
            body: String::new(),
            location: Some(loc),
            no_store: false,
        }
    }
    fn err(status: u16, msg: &str) -> Self {
        Self::json(status, json!({ "error": msg }))
    }
    fn no_store(mut self) -> Self {
        self.no_store = true;
        self
    }

    /// Serialize to HTTP/1.1 bytes.
    pub fn write(&self) -> Vec<u8> {
        let reason = match self.status {
            200 => "OK",
            302 => "Found",
            400 => "Bad Request",
            401 => "Unauthorized",
            404 => "Not Found",
            _ => "Status",
        };
        let mut head = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            self.status,
            reason,
            self.content_type,
            self.body.len()
        );
        if let Some(loc) = &self.location {
            head.push_str(&format!("Location: {loc}\r\n"));
        }
        if self.no_store {
            head.push_str("Cache-Control: no-store\r\nPragma: no-cache\r\n");
        }
        head.push_str("\r\n");
        head.push_str(&self.body);
        head.into_bytes()
    }
}

// ── parsing the request — the encoding lift (fromTerm at α=urlencoded), not an algorithm ──────────
fn split_query(path: &str) -> (&str, &str) {
    path.split_once('?').unwrap_or((path, ""))
}
fn param(qs: &str, key: &str) -> String {
    qs.split('&')
        .find_map(|kv| {
            let (k, v) = kv.split_once('=')?;
            (k == key).then(|| urldecode(v))
        })
        .unwrap_or_default()
}
fn urldecode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                let h = (b[i + 1] as char).to_digit(16);
                let l = (b[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (h, l) {
                    out.push((h * 16 + l) as u8 as char);
                    i += 3;
                } else {
                    out.push('%');
                    i += 1;
                }
            }
            c => {
                out.push(c as char);
                i += 1;
            }
        }
    }
    out
}
/// The authorize request parameters carried through the login form.
#[derive(Default)]
struct AuthParams {
    client: String,
    redirect: String,
    state: String,
    nonce: String,
    challenge: String,
    method: String,
}

impl AuthParams {
    fn from_query(qs: &str) -> Self {
        Self {
            client: param(qs, "client_id"),
            redirect: param(qs, "redirect_uri"),
            state: param(qs, "state"),
            nonce: param(qs, "nonce"),
            challenge: param(qs, "code_challenge"),
            method: param(qs, "code_challenge_method"),
        }
    }
}

fn render_login(issuer: &str, action: &str, p: &AuthParams, error: &str) -> String {
    let err = if error.is_empty() {
        String::new()
    } else {
        format!("<div class=\"error\" role=\"alert\">{error}</div>")
    };
    LOGIN_HTML
        .replace("__ISSUER__", issuer)
        .replace("__ACTION__", action)
        .replace("__CLIENT__", &p.client)
        .replace("__REDIRECT__", &p.redirect)
        .replace("__STATE__", &p.state)
        .replace("__NONCE__", &p.nonce)
        .replace("__CHALLENGE__", &p.challenge)
        .replace("__METHOD__", &p.method)
        .replace("__ERROR__", &err)
}

/// PKCE S256 (RFC 7636 §4.2): `BASE64URL-NoPad(SHA256(code_verifier))` — the value the registered
/// `code_challenge` must equal.
fn pkce_s256(verifier: &str) -> String {
    use wirefold::base64::Engine;
    wirefold::base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(crate::sha256::sha256(verifier.as_bytes()))
}

const CODE_TTL: u64 = 600;
const TOKEN_TTL: u64 = 3600;

/// The provider whose endpoint-path layout a request arrived on — so kleis is a literal drop-in
/// (zero-reconfig) for an app that has the paths hardcoded, not just discovery-driven.
pub enum Flavor {
    Native,
    Logto,
    Keycloak(String), // the realm
}

/// Map an incoming path to its `(flavor, canonical path)`. Logto serves OIDC under `/oidc/*`
/// (node-oidc-provider: `/auth` `/token` `/me` `/jwks`); Keycloak under
/// `/realms/{realm}/protocol/openid-connect/*` (+ `/realms/{realm}/.well-known/...`).
fn route(path: &str) -> (Flavor, String) {
    if let Some(rest) = path.strip_prefix("/oidc") {
        let canon = match rest {
            "/auth" => "/authorize",
            "/me" => "/userinfo",
            "/jwks" => "/.well-known/jwks.json",
            other => other, // /token, /.well-known/openid-configuration
        };
        return (Flavor::Logto, canon.to_string());
    }
    if let Some(rest) = path.strip_prefix("/realms/") {
        if let Some((realm, tail)) = rest.split_once('/') {
            let canon = match tail {
                ".well-known/openid-configuration" => "/.well-known/openid-configuration",
                "protocol/openid-connect/auth" => "/authorize",
                "protocol/openid-connect/token" => "/token",
                "protocol/openid-connect/userinfo" => "/userinfo",
                "protocol/openid-connect/certs" => "/.well-known/jwks.json",
                _ => return (Flavor::Native, path.to_string()),
            };
            return (Flavor::Keycloak(realm.to_string()), canon.to_string());
        }
    }
    (Flavor::Native, path.to_string())
}

impl Flavor {
    /// The endpoint URLs to advertise in discovery, matching the flavor's path layout:
    /// `(issuer, authorize, token, userinfo, jwks)`.
    fn endpoints(&self, issuer: &str) -> (String, String, String, String, String) {
        match self {
            Flavor::Native => (
                issuer.into(),
                format!("{issuer}/authorize"),
                format!("{issuer}/token"),
                format!("{issuer}/userinfo"),
                format!("{issuer}/.well-known/jwks.json"),
            ),
            Flavor::Logto => {
                let b = format!("{issuer}/oidc");
                (
                    b.clone(),
                    format!("{b}/auth"),
                    format!("{b}/token"),
                    format!("{b}/me"),
                    format!("{b}/jwks"),
                )
            }
            Flavor::Keycloak(realm) => {
                let b = format!("{issuer}/realms/{realm}");
                let p = format!("{b}/protocol/openid-connect");
                (
                    b.clone(),
                    format!("{p}/auth"),
                    format!("{p}/token"),
                    format!("{p}/userinfo"),
                    format!("{p}/certs"),
                )
            }
        }
    }
}

/// The OIDC router — Request → Response over the store + the keystore. `tenant` is the
/// multi-tenancy coordinate (a caller using the Keycloak flavor's realm as its tenant, say, would
/// resolve it from the path before calling `handle` — the router itself stays flavor-agnostic).
pub fn handle(
    store: &mut CredentialStore,
    ks: &Keystore,
    issuer: &str,
    tenant: &str,
    req: &Request,
    now: u64,
) -> OidcResponse {
    let (full_path, qs) = split_query(&req.path);
    let (flavor, path) = route(full_path);
    match (req.method.as_str(), path.as_str()) {
        ("GET", "/.well-known/openid-configuration") => {
            let (iss, authorize, token, userinfo, jwks) = flavor.endpoints(issuer);
            OidcResponse::json(
                200,
                json!({
                    "issuer": iss,
                    "authorization_endpoint": authorize,
                    "token_endpoint": token,
                    "userinfo_endpoint": userinfo,
                    "jwks_uri": jwks,
                    "response_types_supported": ["code"],
                    "grant_types_supported": ["authorization_code"],
                    "subject_types_supported": ["public"],
                    "id_token_signing_alg_values_supported": ["ES256"],
                    "scopes_supported": ["openid", "email", "profile"],
                    "claims_supported": ["sub", "iss", "aud", "exp", "iat", "nonce", "email", "name", "preferred_username"],
                    "code_challenge_methods_supported": ["S256"],
                    "token_endpoint_auth_methods_supported": ["none"],
                }),
            )
        }

        ("GET", "/.well-known/jwks.json") => OidcResponse::json(200, ks.jwks()),

        ("GET", "/authorize") => {
            // OAuth 2.0 §3.1.1: response_type required; only the authorization-code flow is supported.
            if param(qs, "response_type") != "code" {
                return OidcResponse::err(400, "unsupported_response_type");
            }
            OidcResponse::html(render_login(
                issuer,
                full_path,
                &AuthParams::from_query(qs),
                "",
            ))
        }

        ("POST", "/authorize") => {
            let f = &req.body;
            let p = AuthParams::from_query(f); // the form carries the authorize params
            let (user, pass) = (param(f, "username"), param(f, "password"));
            if store.authenticate(tenant, &user, &pass).is_none() {
                return OidcResponse::html(render_login(
                    issuer,
                    full_path,
                    &p,
                    "Invalid username or password",
                ));
            }
            // PKCE (RFC 7636): only S256 supported when a challenge is present
            if !p.challenge.is_empty() && p.method != "S256" {
                return OidcResponse::err(400, "invalid_request");
            }
            let code = match crate::urandom_hex(24) {
                Ok(c) => c,
                Err(e) => return OidcResponse::err(500, &e.to_string()),
            };
            let grant = OidcCode {
                tenant: tenant.to_string(),
                user,
                client: p.client,
                redirect: p.redirect.clone(),
                nonce: p.nonce,
                challenge: p.challenge,
            };
            if store.oidc_put_code(&code, &grant, now + CODE_TTL).is_err() {
                return OidcResponse::err(500, "store");
            }
            let sep = if p.redirect.contains('?') { '&' } else { '?' };
            OidcResponse::redirect(format!("{}{sep}code={code}&state={}", p.redirect, p.state))
        }

        ("POST", "/token") => {
            let f = &req.body;
            if param(f, "grant_type") != "authorization_code" {
                return OidcResponse::err(400, "unsupported_grant_type");
            }
            let Some(grant) = store.oidc_take_code(&param(f, "code"), now) else {
                return OidcResponse::err(400, "invalid_grant");
            };
            // RFC 6749 §4.1.3: redirect_uri MUST match the authorize request's
            if param(f, "redirect_uri") != grant.redirect {
                return OidcResponse::err(400, "invalid_grant");
            }
            // PKCE (RFC 7636): if a challenge was registered, the verifier must hash to it (S256)
            if !grant.challenge.is_empty()
                && pkce_s256(&param(f, "code_verifier")) != grant.challenge
            {
                return OidcResponse::err(400, "invalid_grant");
            }
            let Some(account) = store.account(&grant.tenant, &grant.user) else {
                return OidcResponse::err(400, "invalid_grant");
            };
            // OIDC: the id_token `iss` MUST equal the discovery `issuer` for the flavor the client used.
            let iss = flavor.endpoints(issuer).0;
            let claims = IdTokenClaims::for_account(
                &account,
                &iss,
                &grant.client,
                &grant.nonce,
                now,
                TOKEN_TTL,
            );
            let id_token = ks.issue(&claims);
            let access = match crate::urandom_hex(24) {
                Ok(a) => format!("at_{a}"),
                Err(e) => return OidcResponse::err(500, &e.to_string()),
            };
            let _ = store.oidc_put_access(&access, &grant.tenant, &grant.user, now + TOKEN_TTL);
            OidcResponse::json(
                200,
                json!({
                    "access_token": access,
                    "id_token": id_token,
                    "token_type": "Bearer",
                    "expires_in": TOKEN_TTL,
                }),
            )
            .no_store()
        }

        ("GET", "/userinfo") => {
            let bearer = req
                .header("authorization")
                .and_then(|h| h.strip_prefix("Bearer "));
            let Some((token_tenant, user)) = bearer.and_then(|t| store.oidc_get_access(t, now))
            else {
                return OidcResponse::err(401, "invalid_token");
            };
            let Some(a) = store.account(&token_tenant, &user) else {
                return OidcResponse::err(401, "invalid_token");
            };
            OidcResponse::json(
                200,
                json!({
                    "sub": a.username,
                    "email": a.email,
                    "name": a.name,
                    "preferred_username": a.username,
                }),
            )
        }

        _ => OidcResponse::err(404, "no route"),
    }
}

/// Parse a management-API users path → the target id (`""` for the collection), or `None` if it isn't
/// a users route. Keycloak Admin REST (`/admin/realms/{realm}/users[/{id}]`) + Logto Management
/// (`/api/users[/{id}]`).
fn admin_users_id(path: &str) -> Option<String> {
    if let Some(rest) = path.strip_prefix("/api/users") {
        return Some(rest.trim_start_matches('/').to_string());
    }
    if let Some(rest) = path.strip_prefix("/admin/realms/") {
        if let Some((_realm, tail)) = rest.split_once('/') {
            if let Some(after) = tail.strip_prefix("users") {
                return Some(after.trim_start_matches('/').to_string());
            }
        }
    }
    None
}

/// **The management API masquerade** — Keycloak Admin REST + Logto Management user CRUD over the kleis
/// account store. `None` if the path isn't an admin route (the serve loop then tries the OIDC wire).
/// Gated by the admin bearer token; both providers' field names are accepted. `admin_token` doubles
/// as the tenant coordinate, same rationale as `wire::handle`'s `root`.
pub fn handle_admin(
    store: &mut CredentialStore,
    admin_token: &str,
    req: &Request,
    _now: u64,
) -> Option<OidcResponse> {
    let (path, qs) = split_query(&req.path);
    if path == "/admin/console" {
        return Some(admin_console(store, admin_token, req, qs));
    }
    let id = admin_users_id(path)?;
    if req
        .header("authorization")
        .and_then(|h| h.strip_prefix("Bearer "))
        != Some(admin_token)
    {
        return Some(OidcResponse::err(401, "unauthorized"));
    }
    let tenant = admin_token;
    let user_json = |a: &crate::Account| json!({ "id": a.username, "username": a.username, "email": a.email, "name": a.name, "enabled": true });
    match (req.method.as_str(), id.is_empty()) {
        ("POST", true) => {
            let v: serde_json::Value = serde_json::from_str(&req.body).unwrap_or(json!({}));
            let username = v["username"].as_str().unwrap_or("").to_string();
            if username.is_empty() {
                return Some(OidcResponse::err(400, "username required"));
            }
            let email = v["email"]
                .as_str()
                .or_else(|| v["primaryEmail"].as_str())
                .unwrap_or("");
            let name = v["name"].as_str().map(str::to_string).unwrap_or_else(|| {
                format!(
                    "{} {}",
                    v["firstName"].as_str().unwrap_or(""),
                    v["lastName"].as_str().unwrap_or("")
                )
                .trim()
                .to_string()
            });
            let password = v["password"]
                .as_str()
                .or_else(|| v["credentials"][0]["value"].as_str())
                .unwrap_or("");
            match store.create_account(tenant, &username, password, email, &name) {
                Ok(true) => store
                    .account(tenant, &username)
                    .map(|a| OidcResponse::json(201, user_json(&a))),
                Ok(false) => Some(OidcResponse::err(409, "user exists")),
                Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                    Some(OidcResponse::err(400, &e.to_string()))
                }
                Err(e) => Some(OidcResponse::err(500, &e.to_string())),
            }
        }
        ("GET", true) => {
            let users: Vec<serde_json::Value> = store
                .list_accounts(tenant)
                .into_iter()
                .filter_map(|u| store.account(tenant, &u))
                .map(|a| user_json(&a))
                .collect();
            Some(OidcResponse::json(200, json!(users)))
        }
        ("GET", false) => store
            .account(tenant, &id)
            .map(|a| OidcResponse::json(200, user_json(&a)))
            .or_else(|| Some(OidcResponse::err(404, "not found"))),
        ("DELETE", false) => {
            // A failed delete must not look like a success: the account (and its keys/sessions) would live on.
            if let Err(e) = store.delete_account(tenant, &id) {
                let status = if e.kind() == std::io::ErrorKind::InvalidInput {
                    400
                } else {
                    503
                };
                return Some(OidcResponse::err(status, "account deletion failed"));
            }
            Some(OidcResponse {
                status: 204,
                content_type: "application/json",
                body: String::new(),
                location: None,
                no_store: false,
            })
        }
        _ => Some(OidcResponse::err(405, "method not allowed")),
    }
}

/// The admin console: our own plain-HTML page (no third-party template). `__ROWS__`/`__TOKEN__`
/// are filled per render.
const CONSOLE_HTML: &str = r#"<!DOCTYPE html>
<html lang="en"><head>
<meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>Admin — Accounts</title>
<style>
body{font-family:system-ui,sans-serif;margin:0;padding:1.5rem;max-width:60rem}
table{border-collapse:collapse;width:100%;margin:1rem 0}
th,td{text-align:left;padding:.4rem .6rem;border-bottom:1px solid #ddd}
input{padding:.4rem;border:1px solid #bbb;border-radius:4px}
button{padding:.45rem 1rem;border:0;border-radius:4px;background:#0b57d0;color:#fff}
.create{display:flex;flex-wrap:wrap;gap:.5rem;margin-top:.5rem}
</style></head><body>
<h1>Accounts</h1>
<table id="accounts">
  <thead><tr><th scope="col">Username</th><th scope="col">Email</th><th scope="col">Name</th><th></th></tr></thead>
  <tbody>__ROWS__</tbody>
</table>
<h2>Create user</h2>
<form id="console" method="post" class="create">
  <input type="hidden" name="token" value="__TOKEN__">
  <input name="username" placeholder="Username" required>
  <input name="email" placeholder="Email">
  <input name="name" placeholder="Name">
  <input name="password" type="password" placeholder="Password" required>
  <button type="submit">Create</button>
</form></body></html>"#;

const CONSOLE_PROMPT: &str = r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><title>Admin</title>
<style>
body{font-family:system-ui,sans-serif;margin:0;padding:1.5rem}
main{max-width:22rem}
input{width:100%;box-sizing:border-box;padding:.45rem;margin:.4rem 0;border:1px solid #bbb;border-radius:4px}
button{padding:.5rem 1.3rem;border:0;border-radius:4px;background:#0b57d0;color:#fff}
</style></head><body><main>
<h1>Admin console</h1>
<form id="console-prompt" method="get">
<input name="token" type="password" placeholder="Admin token" autofocus>
<button type="submit">Enter</button></form></main></body></html>"#;

fn render_console(token: &str, rows: &str) -> String {
    CONSOLE_HTML
        .replace("__TOKEN__", token)
        .replace("__ROWS__", rows)
}

/// The admin console GUI — list / create / delete users over the same store the
/// management API uses. Browser-gated by the admin token (hidden field / `?token=`); a wrong token
/// shows the prompt.
fn admin_console(
    store: &mut CredentialStore,
    admin_token: &str,
    req: &Request,
    qs: &str,
) -> OidcResponse {
    let token = if req.method == "POST" {
        param(&req.body, "token")
    } else {
        param(qs, "token")
    };
    if token != admin_token {
        return OidcResponse::html(CONSOLE_PROMPT.to_string());
    }
    if req.method == "POST" {
        let f = &req.body;
        if param(f, "action") == "delete" {
            let _ = store.delete_account(admin_token, &param(f, "username"));
        } else {
            let u = param(f, "username");
            if !u.is_empty() {
                let _ = store.create_account(
                    admin_token,
                    &u,
                    &param(f, "password"),
                    &param(f, "email"),
                    &param(f, "name"),
                );
            }
        }
        return OidcResponse::redirect(format!("/admin/console?token={token}"));
    }
    // GET — the Web visibility read (pmapAt over the account node set), rendered to table rows
    let rows: String = store
        .list_accounts(admin_token)
        .into_iter()
        .filter_map(|u| store.account(admin_token, &u))
        .map(|a| format!(
            "<tr><td>{}</td><td>{}</td><td>{}</td><td><form method=\"post\" style=\"display:inline\"><input type=\"hidden\" name=\"token\" value=\"{}\"><input type=\"hidden\" name=\"action\" value=\"delete\"><input type=\"hidden\" name=\"username\" value=\"{}\"><button class=\"btn btn-sm btn-danger\">delete</button></form></td></tr>",
            a.username, a.email, a.name, token, a.username
        ))
        .collect();
    OidcResponse::html(render_console(&token, &rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::Request;
    use std::path::PathBuf;

    const T: &str = "t";

    /// Seeds "alice" within `tenant` — callers must pass whatever tenant their later `handle`/
    /// `handle_admin` calls will use (for the admin tests, that's their `admin_token`, since it
    /// doubles as the tenant), or alice is invisible to them.
    fn store(name: &str, tenant: &str) -> CredentialStore {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(name);
        let _ = std::fs::remove_dir_all(&p);
        let mut s = CredentialStore::open(&p).unwrap();
        s.create_account(tenant, "alice", "hunter2", "alice@x.io", "Alice")
            .unwrap();
        s
    }
    fn get(path: &str) -> Request {
        Request {
            method: "GET".into(),
            path: path.into(),
            headers: vec![],
            body: String::new(),
        }
    }
    fn post(path: &str, body: &str) -> Request {
        Request {
            method: "POST".into(),
            path: path.into(),
            headers: vec![],
            body: body.into(),
        }
    }
    fn del(path: &str) -> Request {
        Request {
            method: "DELETE".into(),
            path: path.into(),
            headers: vec![],
            body: String::new(),
        }
    }
    fn auth(mut r: Request, token: &str) -> Request {
        r.headers
            .push(("Authorization".into(), format!("Bearer {token}")));
        r
    }

    #[test]
    fn discovery_and_jwks() {
        let mut s = store("ow_disco", T);
        let ks = Keystore::generate();
        let d = handle(
            &mut s,
            &ks,
            "https://id.example",
            T,
            &get("/.well-known/openid-configuration"),
            0,
        );
        let doc: serde_json::Value = serde_json::from_str(&d.body).unwrap();
        assert_eq!(
            doc["authorization_endpoint"],
            "https://id.example/authorize"
        );
        let j = handle(
            &mut s,
            &ks,
            "https://id.example",
            T,
            &get("/.well-known/jwks.json"),
            0,
        );
        assert!(j.body.contains("\"kid\""));
    }

    #[test]
    fn full_authorization_code_flow() {
        let mut s = store("ow_flow", T);
        let ks = Keystore::generate();
        let now = 2_000_000_000;
        let iss = "https://id.example";

        // 1. /authorize serves the login page with the params embedded
        let page = handle(&mut s, &ks, iss, T, &get("/authorize?response_type=code&client_id=app1&redirect_uri=https%3A%2F%2Fapp%2Fcb&state=xyz&nonce=n0"), now);
        assert_eq!(page.content_type, "text/html; charset=utf-8");
        assert!(page.body.contains("id=\"login\"")); // the login page
        assert!(page.body.contains("https://app/cb")); // redirect_uri decoded into the hidden field

        // 2. POST the login → 302 to redirect_uri?code=...
        let login = handle(&mut s, &ks, iss, T, &post("/authorize", "username=alice&password=hunter2&client_id=app1&redirect_uri=https%3A%2F%2Fapp%2Fcb&state=xyz&nonce=n0"), now);
        assert_eq!(login.status, 302);
        let loc = login.location.unwrap();
        assert!(loc.starts_with("https://app/cb?code="));
        assert!(loc.contains("&state=xyz"));
        let code = loc
            .split("code=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_string();

        // 3. POST /token (code → id_token + access_token)
        let tok = handle(
            &mut s,
            &ks,
            iss,
            T,
            &post(
                "/token",
                &format!(
                    "grant_type=authorization_code&code={code}&redirect_uri=https%3A%2F%2Fapp%2Fcb"
                ),
            ),
            now,
        );
        assert_eq!(tok.status, 200);
        let body: serde_json::Value = serde_json::from_str(&tok.body).unwrap();
        let id_token = body["id_token"].as_str().unwrap();
        let access = body["access_token"].as_str().unwrap().to_string();

        // 4. the id_token verifies against the JWKS, claims correct
        let got =
            crate::oidc::verify(id_token, &ks.decoding_key(), "app1").expect("id_token verifies");
        assert_eq!(got.sub, "alice");
        assert_eq!(got.email, "alice@x.io");
        assert_eq!(got.nonce, "n0");

        // 5. /userinfo with the access token
        let mut ui = get("/userinfo");
        ui.headers
            .push(("Authorization".into(), format!("Bearer {access}")));
        let info = handle(&mut s, &ks, iss, T, &ui, now);
        let claims: serde_json::Value = serde_json::from_str(&info.body).unwrap();
        assert_eq!(claims["sub"], "alice");
        assert_eq!(claims["email"], "alice@x.io");

        // a wrong password is refused (re-renders the login with an error)
        let bad = handle(&mut s, &ks, iss, T, &post("/authorize", "username=alice&password=wrong&client_id=app1&redirect_uri=https%3A%2F%2Fapp%2Fcb&state=&nonce="), now);
        assert_eq!(bad.status, 200);
        assert!(bad.body.contains("Invalid username or password"));

        // the code is one-time — a second redemption fails
        let replay = handle(
            &mut s,
            &ks,
            iss,
            T,
            &post(
                "/token",
                &format!(
                    "grant_type=authorization_code&code={code}&redirect_uri=https%3A%2F%2Fapp%2Fcb"
                ),
            ),
            now,
        );
        assert_eq!(replay.status, 400);
    }

    #[test]
    fn path_masquerade_logto_and_keycloak() {
        let mut s = store("ow_flavor", T);
        let ks = Keystore::generate();
        let iss = "https://id.example";

        // Logto: discovery under /oidc/.well-known/... advertises /oidc/* endpoints
        let d = handle(
            &mut s,
            &ks,
            iss,
            T,
            &get("/oidc/.well-known/openid-configuration"),
            0,
        );
        let doc: serde_json::Value = serde_json::from_str(&d.body).unwrap();
        assert_eq!(doc["issuer"], "https://id.example/oidc");
        assert_eq!(
            doc["authorization_endpoint"],
            "https://id.example/oidc/auth"
        );
        assert_eq!(doc["token_endpoint"], "https://id.example/oidc/token");
        assert_eq!(doc["userinfo_endpoint"], "https://id.example/oidc/me");
        assert_eq!(doc["jwks_uri"], "https://id.example/oidc/jwks");
        // the logto token path routes to the canonical handler (400 invalid_grant, not 404)
        assert_eq!(
            handle(
                &mut s,
                &ks,
                iss,
                T,
                &post("/oidc/token", "grant_type=authorization_code&code=x"),
                0
            )
            .status,
            400
        );

        // Keycloak: realm-scoped discovery + endpoints
        let k = handle(
            &mut s,
            &ks,
            iss,
            T,
            &get("/realms/myrealm/.well-known/openid-configuration"),
            0,
        );
        let kd: serde_json::Value = serde_json::from_str(&k.body).unwrap();
        assert_eq!(kd["issuer"], "https://id.example/realms/myrealm");
        assert_eq!(
            kd["token_endpoint"],
            "https://id.example/realms/myrealm/protocol/openid-connect/token"
        );
        assert_eq!(
            kd["jwks_uri"],
            "https://id.example/realms/myrealm/protocol/openid-connect/certs"
        );
        // the keycloak authorize path serves the login GUI, posting back to the keycloak path
        let ka = handle(&mut s, &ks, iss, T, &get("/realms/myrealm/protocol/openid-connect/auth?response_type=code&client_id=a&redirect_uri=https%3A%2F%2Fa%2Fcb&state=s&nonce=n"), 0);
        assert!(ka.body.contains("id=\"login\""));
        assert!(ka
            .body
            .contains("action=\"/realms/myrealm/protocol/openid-connect/auth\""));
    }

    #[test]
    fn management_api_keycloak_and_logto() {
        let tk = "admintoken";
        let mut s = store("ow_admin", tk); // seeds alice within tk's tenant

        // not an admin path → None (falls through to OIDC); wrong token → 401
        assert!(handle_admin(&mut s, tk, &get("/authorize"), 0).is_none());
        assert_eq!(
            handle_admin(&mut s, tk, &get("/api/users"), 0)
                .unwrap()
                .status,
            401
        );

        // Logto create (primaryEmail/name/password) — and the password actually takes
        let r = handle_admin(
            &mut s,
            tk,
            &auth(
                post(
                    "/api/users",
                    r#"{"username":"bob","primaryEmail":"bob@x.io","name":"Bob","password":"pw"}"#,
                ),
                tk,
            ),
            0,
        )
        .unwrap();
        assert_eq!(r.status, 201);
        assert!(s.authenticate(tk, "bob", "pw").is_some());
        assert_eq!(
            handle_admin(
                &mut s,
                tk,
                &auth(
                    post("/api/users", r#"{"username":"bob","password":"x"}"#),
                    tk
                ),
                0
            )
            .unwrap()
            .status,
            409
        );

        // Keycloak create (credentials array + firstName/lastName)
        let kc = r#"{"username":"carol","email":"carol@x.io","firstName":"Carol","lastName":"Jones","credentials":[{"type":"password","value":"pw2"}]}"#;
        assert_eq!(
            handle_admin(
                &mut s,
                tk,
                &auth(post("/admin/realms/myrealm/users", kc), tk),
                0
            )
            .unwrap()
            .status,
            201
        );
        assert!(s.authenticate(tk, "carol", "pw2").is_some());

        // get one (Keycloak path, id = username)
        let g = handle_admin(
            &mut s,
            tk,
            &auth(get("/admin/realms/myrealm/users/carol"), tk),
            0,
        )
        .unwrap();
        let gv: serde_json::Value = serde_json::from_str(&g.body).unwrap();
        assert_eq!(gv["email"], "carol@x.io");
        assert_eq!(gv["name"], "Carol Jones");

        // list (Logto path) — alice + bob + carol
        let l = handle_admin(&mut s, tk, &auth(get("/api/users"), tk), 0).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&l.body)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            3
        );

        // delete (Logto path)
        assert_eq!(
            handle_admin(&mut s, tk, &auth(del("/api/users/bob"), tk), 0)
                .unwrap()
                .status,
            204
        );
        assert!(s.account(tk, "bob").is_none());
    }

    #[test]
    fn pkce_and_redirect_uri_and_response_type() {
        // PKCE S256 matches the RFC 7636 Appendix B vector — proves the hash is correct
        assert_eq!(
            pkce_s256("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );

        let mut s = store("ow_pkce", T);
        let ks = Keystore::generate();
        let now = 2_000_000_000;
        let iss = "https://id.example";
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = pkce_s256(verifier);

        let auth = |challenge: &str| {
            format!(
            "username=alice&password=hunter2&client_id=app1&redirect_uri=https%3A%2F%2Fa%2Fcb&state=s&nonce=n&code_challenge={challenge}&code_challenge_method=S256"
        )
        };
        let code_of = |r: OidcResponse| {
            r.location
                .unwrap()
                .split("code=")
                .nth(1)
                .unwrap()
                .split('&')
                .next()
                .unwrap()
                .to_string()
        };

        // missing response_type → rejected
        assert_eq!(
            handle(&mut s, &ks, iss, T, &get("/authorize?client_id=a"), now).status,
            400
        );

        // PKCE: a code bound to a challenge can't be redeemed without the verifier
        let c1 = code_of(handle(
            &mut s,
            &ks,
            iss,
            T,
            &post("/authorize", &auth(&challenge)),
            now,
        ));
        assert_eq!(
            handle(
                &mut s,
                &ks,
                iss,
                T,
                &post(
                    "/token",
                    &format!(
                        "grant_type=authorization_code&code={c1}&redirect_uri=https%3A%2F%2Fa%2Fcb"
                    )
                ),
                now
            )
            .status,
            400
        );

        // with the verifier it succeeds, and the token response is Cache-Control: no-store
        let c2 = code_of(handle(
            &mut s,
            &ks,
            iss,
            T,
            &post("/authorize", &auth(&challenge)),
            now,
        ));
        let ok = handle(&mut s, &ks, iss, T, &post("/token", &format!("grant_type=authorization_code&code={c2}&redirect_uri=https%3A%2F%2Fa%2Fcb&code_verifier={verifier}")), now);
        assert_eq!(ok.status, 200);
        assert!(ok.no_store, "token response must be no-store");

        // redirect_uri mismatch at /token → rejected (RFC 6749 §4.1.3)
        let c3 = code_of(handle(&mut s, &ks, iss, T, &post("/authorize", "username=alice&password=hunter2&client_id=app1&redirect_uri=https%3A%2F%2Fa%2Fcb&state=s&nonce=n"), now));
        assert_eq!(handle(&mut s, &ks, iss, T, &post("/token", &format!("grant_type=authorization_code&code={c3}&redirect_uri=https%3A%2F%2Fevil%2Fcb")), now).status, 400);
    }

    #[test]
    fn id_token_iss_matches_flavored_discovery() {
        // a Logto-discovered client gets iss=".../oidc"; the id_token's iss must match exactly
        let mut s = store("ow_iss", T);
        let ks = Keystore::generate();
        let now = 2_000_000_000;
        let iss = "https://id.example";
        let login = handle(&mut s, &ks, iss, T, &post("/oidc/auth", "username=alice&password=hunter2&client_id=app1&redirect_uri=https%3A%2F%2Fa%2Fcb&state=s&nonce=n"), now);
        let code = login
            .location
            .unwrap()
            .split("code=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap()
            .to_string();
        let tok = handle(
            &mut s,
            &ks,
            iss,
            T,
            &post(
                "/oidc/token",
                &format!(
                    "grant_type=authorization_code&code={code}&redirect_uri=https%3A%2F%2Fa%2Fcb"
                ),
            ),
            now,
        );
        let body: serde_json::Value = serde_json::from_str(&tok.body).unwrap();
        let got = crate::oidc::verify(
            body["id_token"].as_str().unwrap(),
            &ks.decoding_key(),
            "app1",
        )
        .unwrap();
        assert_eq!(
            got.iss, "https://id.example/oidc",
            "id_token iss == the flavored discovery issuer"
        );
    }

    #[test]
    fn admin_console_lists_creates_deletes() {
        let tk = "admintoken";
        let mut s = store("ow_console", tk); // seeds alice within tk's tenant
                                             // no/wrong token → the prompt
        assert!(handle_admin(&mut s, tk, &get("/admin/console"), 0)
            .unwrap()
            .body
            .contains("Admin token"));
        // GET with token → the console page, listing alice
        let page =
            handle_admin(&mut s, tk, &get(&format!("/admin/console?token={tk}")), 0).unwrap();
        assert!(page.body.contains("id=\"accounts\""));
        assert!(page.body.contains("<h1>Accounts</h1>"));
        assert!(page.body.contains(">alice</td>"));
        // POST create dave → 302 back to the console, password takes
        assert_eq!(
            handle_admin(
                &mut s,
                tk,
                &post(
                    "/admin/console",
                    &format!("token={tk}&username=dave&email=dave@x&name=Dave&password=pw")
                ),
                0
            )
            .unwrap()
            .status,
            302
        );
        assert!(s.authenticate(tk, "dave", "pw").is_some());
        // POST delete alice
        handle_admin(
            &mut s,
            tk,
            &post(
                "/admin/console",
                &format!("token={tk}&action=delete&username=alice"),
            ),
            0,
        );
        assert!(s.account(tk, "alice").is_none());
    }
}

//! `kleis` as a TCP service. Two masquerades over the one credential+identity store:
//!   * `kleis serve …`      — API keys + Vault (the credential plane).
//!   * `kleis oidc serve …` — the OIDC provider (replaces Keycloak/Logto/Kanidm/FreeIPA; feature `oidc`).
//!
//! The clock is read only here at the edge; the library takes `now` as a parameter.

use kleis::wire::{
    handle_with, read_request, read_secret_file, refuse_legacy_store, IssueGate, IssuePolicy,
    Request, ResolveGate, ServiceGates, TenantRoots, DEFAULT_RESOLVE_UNKNOWN_PER_MINUTE,
};
use kleis::{AdminAction, AnchorPolicy, CredentialStore, FileAnchor, StoreOptions};
#[cfg(feature = "oidc")]
use std::io::Read;
use std::io::Write;
use std::net::TcpListener;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn die(msg: &str) -> ! {
    eprintln!("kleis: {msg}");
    std::process::exit(1)
}

fn env_flag(name: &str) -> bool {
    matches!(std::env::var(name).as_deref(), Ok("1" | "true" | "yes"))
}

/// Store options from the environment (see the README's "Backup, restore and rollback"):
///   KLEIS_ANCHOR=<path>          head anchor file, on storage OUTSIDE the data directory (required
///                                 unless KLEIS_NO_ANCHOR=1 — a store without an anchor cannot detect a restore)
///   KLEIS_NO_ANCHOR=1            run without rollback detection (explicit opt-out)
///   KLEIS_ANCHOR_POLICY=best-effort|fail-closed   (default best-effort)
///   KLEIS_INIT_ANCHOR=1          adopt an empty anchor for an already-populated store (one time)
///   KLEIS_ACK_ROLLBACK=<epoch>   continue after a detected rollback (invalidates sessions/codes, quarantines keys)
///   KLEIS_REPAIR=1               truncate a torn final log record (never mid-file corruption)
fn store_options(dir: &str) -> Result<StoreOptions, String> {
    let mut o = StoreOptions::default();
    match (std::env::var("KLEIS_ANCHOR"), env_flag("KLEIS_NO_ANCHOR")) {
        (Ok(path), false) => {
            if path.trim().is_empty() {
                return Err("KLEIS_ANCHOR is set but empty; give a file path on storage outside the data dir".into());
            }
            let a = FileAnchor::outside_of(std::path::Path::new(dir), path).map_err(|e| e.to_string())?;
            if a.shares_volume_with(std::path::Path::new(dir)) == Some(true) {
                eprintln!(
                    "kleis: WARNING: the anchor is on the same filesystem as {dir}; a volume-level restore                      would rewind both and defeat rollback detection. Put it on separate storage."
                );
            }
            o = o.with_anchor(Arc::new(a));
        }
        (Err(_), true) => eprintln!("kleis: WARNING: running WITHOUT a head anchor (KLEIS_NO_ANCHOR=1); a restored data directory will not be detected"),
        (Ok(_), true) => return Err("set only one of KLEIS_ANCHOR and KLEIS_NO_ANCHOR".into()),
        (Err(_), false) => return Err("set KLEIS_ANCHOR=<path outside the data dir> (or KLEIS_NO_ANCHOR=1 to opt out of rollback detection)".into()),
    }
    match std::env::var("KLEIS_ANCHOR_POLICY").as_deref() {
        Ok("fail-closed") => o = o.with_anchor_policy(AnchorPolicy::FailClosed),
        Ok("best-effort") | Err(_) => {}
        Ok(other) => {
            return Err(format!(
                "KLEIS_ANCHOR_POLICY must be best-effort or fail-closed, not {other:?}"
            ))
        }
    }
    if env_flag("KLEIS_INIT_ANCHOR") {
        o = o.initialize_anchor();
    }
    if env_flag("KLEIS_REPAIR") {
        o = o.repairing();
    }
    if let Ok(v) = std::env::var("KLEIS_ACK_ROLLBACK") {
        o = o.acknowledge_rollback(
            v.parse()
                .map_err(|_| "KLEIS_ACK_ROLLBACK must be an epoch number".to_string())?,
        );
    }
    Ok(o)
}

/// Where tokens and roots come from (all files, all owner-only `0600`; nothing secret is ever an argv
/// entry, where `ps` would show it):
///   KLEIS_ROOTS_FILE=<path>               the tenant roots: one `<tenant-id> sha256:<64 hex>` per line
///                                          (`printf %s "$TOKEN" | sha256sum`). Unset = no root token exists, so
///                                          the Unkey/Vault routes answer 401 to everyone.
///   KLEIS_RESERVED_TENANTS=a,b            tenant ids no root and no issued key may use (e.g. `platform`)
///   KLEIS_SERVICE_TOKEN_FILE=<path>       the `keys.resolve` token; unset = the route is DISABLED (404)
///   KLEIS_RESOLVE_UNKNOWN_PER_MINUTE=<n>  budget of NOT_FOUND answers per minute (default 300; see ResolveGate)
///   KLEIS_ISSUE_TOKEN_FILE=<path>         the key-administration token (`keys.issue|list|revoke`); unset = those
///                                          routes are DISABLED (404)
///   KLEIS_ISSUE_DENY_SCOPES=a,b           scopes that can never be put on a key
///   KLEIS_ISSUE_MAX_KEYS_PER_TENANT=<n>   (default 500)        KLEIS_ISSUE_PER_MINUTE=<n>   (default 120)
/// The three credentials must be pairwise different (a service token that is also a root, or the
/// resolve token that is also the issue token, is refused at start).
fn gates_and_roots() -> Result<(TenantRoots, ServiceGates), String> {
    let reserved: Vec<String> = std::env::var("KLEIS_RESERVED_TENANTS")
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let roots = match std::env::var("KLEIS_ROOTS_FILE") {
        Ok(path) if path.trim().is_empty() => {
            return Err("KLEIS_ROOTS_FILE is set but empty".into())
        }
        Ok(path) => TenantRoots::from_file(std::path::Path::new(&path), &reserved)?,
        Err(_) => TenantRoots::new().with_reserved(reserved.iter().cloned()),
    };
    let num = |name: &str, default: u64| -> Result<u64, String> {
        match std::env::var(name) {
            Ok(v) => v.parse().map_err(|_| format!("{name} must be a number")),
            Err(_) => Ok(default),
        }
    };
    let resolve = match std::env::var("KLEIS_SERVICE_TOKEN_FILE") {
        Ok(path) if path.trim().is_empty() => {
            return Err("KLEIS_SERVICE_TOKEN_FILE is set but empty".into())
        }
        Ok(path) => ResolveGate::from_file(
            std::path::Path::new(&path),
            u32::try_from(num(
                "KLEIS_RESOLVE_UNKNOWN_PER_MINUTE",
                u64::from(DEFAULT_RESOLVE_UNKNOWN_PER_MINUTE),
            )?)
            .map_err(|_| "KLEIS_RESOLVE_UNKNOWN_PER_MINUTE is too large".to_string())?,
        )?,
        Err(_) => ResolveGate::disabled(),
    };
    let issue = match std::env::var("KLEIS_ISSUE_TOKEN_FILE") {
        Ok(path) if path.trim().is_empty() => {
            return Err("KLEIS_ISSUE_TOKEN_FILE is set but empty".into())
        }
        Ok(path) => {
            let policy = IssuePolicy {
                reserved_tenants: reserved.clone(),
                denied_scopes: std::env::var("KLEIS_ISSUE_DENY_SCOPES")
                    .map(|v| {
                        v.split(',')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default(),
                max_keys_per_tenant: usize::try_from(num("KLEIS_ISSUE_MAX_KEYS_PER_TENANT", 500)?)
                    .map_err(|_| "KLEIS_ISSUE_MAX_KEYS_PER_TENANT is too large".to_string())?,
                max_per_minute: u32::try_from(num("KLEIS_ISSUE_PER_MINUTE", 120)?)
                    .map_err(|_| "KLEIS_ISSUE_PER_MINUTE is too large".to_string())?,
            };
            IssueGate::from_file(std::path::Path::new(&path), policy)?
        }
        Err(_) => IssueGate::disabled(),
    };
    for (what, d) in [
        ("service (resolve) token", resolve.token_digest()),
        ("key-administration token", issue.token_digest()),
    ] {
        if d.is_some_and(|d| roots.has_digest(&d)) {
            return Err(format!(
                "the {what} must differ from every tenant root token"
            ));
        }
    }
    if resolve.token_digest().is_some() && resolve.token_digest() == issue.token_digest() {
        return Err(
            "the service (resolve) token and the key-administration token must differ".into(),
        );
    }
    Ok((roots, ServiceGates { resolve, issue }))
}

/// The unseal seed, from `KLEIS_UNSEAL_SEED_FILE` (a `0600` file; trailing newline trimmed). Never argv.
fn unseal_seed() -> Result<Option<Vec<u8>>, String> {
    match std::env::var("KLEIS_UNSEAL_SEED_FILE") {
        Ok(path) => {
            let seed = read_secret_file(std::path::Path::new(&path), "unseal seed")?;
            if seed.is_empty() {
                return Err("the unseal seed file is empty".into());
            }
            Ok(Some(seed.into_bytes()))
        }
        Err(_) => Ok(None),
    }
}

fn open_store(dir: &str) -> CredentialStore {
    let opts = store_options(dir).unwrap_or_else(|e| die(&e));
    let store = CredentialStore::open_with(dir, opts).unwrap_or_else(|e| die(&e.to_string()));
    for r in store.repairs() {
        eprintln!(
            "kleis: repaired torn tail of {} at offset {} (report: {})",
            r.log.display(),
            r.offset,
            r.report_path.display()
        );
    }
    eprintln!(
        "kleis: store epoch {} (platform generation {})",
        store.epoch(),
        store.platform_generation()
    );
    store
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("serve") if args.len() == 4 => serve_credentials(&args),
        Some("serve") if args.len() > 4 => {
            eprintln!(
                "kleis: `serve` no longer takes a root token or unseal seed on the command line (where `ps` shows them):\n\
                 \x20 root tokens come from KLEIS_ROOTS_FILE (tenant id + sha256 per line), the seed from KLEIS_UNSEAL_SEED_FILE.\n\
                 \x20 The root token is no longer the tenant: see the README, \"Tenants and roots\"."
            );
            std::process::exit(2);
        }
        Some("migrate-tenant") if args.len() >= 5 => migrate_tenant(&args),
        #[cfg(feature = "oidc")]
        Some("oidc") if args.len() >= 5 && args[2] == "serve" => serve_oidc(&args),
        _ => {
            eprintln!("usage:");
            eprintln!("  kleis serve <port> <dir>                              # API keys + Vault (config: env, see README)");
            eprintln!("  kleis migrate-tenant <dir> <legacy-token-file> <tenant-id> [--apply]   # re-tenant a legacy store");
            #[cfg(feature = "oidc")]
            eprintln!("  kleis oidc serve <port> <dir> [issuer-url]            # OIDC provider");
            std::process::exit(2);
        }
    }
}

fn serve_credentials(args: &[String]) {
    let port: u16 = args[2]
        .parse()
        .unwrap_or_else(|_| die("port must be a number"));
    let dir = args[3].clone();
    let (roots, mut gates) = gates_and_roots().unwrap_or_else(|e| die(&e));
    let mut store = open_store(&dir);
    // A store written when the root token doubled as the tenant is refused, not served and not
    // silently converted: see `kleis migrate-tenant`.
    refuse_legacy_store(&store, &roots).unwrap_or_else(|e| die(&e));
    if let Some(seed) = unseal_seed().unwrap_or_else(|e| die(&e)) {
        store.unseal(&seed);
    }
    let listener =
        TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|e| die(&format!("bind: {e}")));
    eprintln!(
        "kleis credential wire on 127.0.0.1:{port} — API keys + Vault, dir={dir}, {} tenant root(s), keys.resolve {}, keys.issue/list/revoke {}",
        roots.len(),
        if gates.resolve.enabled() { "ENABLED" } else { "disabled" },
        if gates.issue.enabled() { "ENABLED" } else { "disabled" },
    );
    for conn in listener.incoming() {
        let Ok(mut sock) = conn else { continue };
        // One connection at a time: a peer that stalls must not hold the listener.
        let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = sock.set_write_timeout(Some(Duration::from_secs(5)));
        let raw = match read_request(&mut sock, 65536) {
            Ok(Some(raw)) => raw,
            Ok(None) => {
                let _ = sock.write_all(
                    &kleis::wire::Response {
                        status: 400,
                        body: "{\"error\":\"bad request\"}".into(),
                    }
                    .write(),
                );
                continue;
            }
            Err(_) => continue,
        };
        let resp = match Request::parse(&raw) {
            Some(req) => handle_with(&mut store, &roots, &mut gates, &req, now_secs()),
            None => kleis::wire::Response {
                status: 400,
                body: "{\"error\":\"bad request\"}".into(),
            },
        };
        let _ = sock.write_all(&resp.write());
    }
}

/// `kleis migrate-tenant <dir> <legacy-token-file> <tenant-id> [--apply]`: move everything a legacy store
/// keeps under the former root token string to the non-secret tenant id. Offline (it takes the store's
/// exclusive LOCK, so a running server makes it fail), a dry run unless `--apply`. With `--apply` the
/// operator is named by `KLEIS_ADMIN_ACTOR` (audited), and a store holding secrets for the legacy tenant
/// needs `KLEIS_UNSEAL_SEED_FILE`. Afterwards ROTATE the legacy root token.
fn migrate_tenant(args: &[String]) {
    let dir = &args[2];
    let legacy = read_secret_file(std::path::Path::new(&args[3]), "legacy token")
        .unwrap_or_else(|e| die(&e));
    let to = &args[4];
    let apply = args.iter().skip(5).any(|a| a == "--apply");
    if args.iter().skip(5).any(|a| a != "--apply") {
        die("only --apply is accepted after the tenant id");
    }
    let mut store = open_store(dir);
    let plan = store.tenant_inventory(&legacy);
    eprintln!(
        "kleis: legacy tenant -> {to}: keys={} rel={} secrets={} leases={} accounts={} sessions={}",
        plan.keys, plan.rel, plan.secrets, plan.leases, plan.accounts, plan.sessions
    );
    if !apply {
        eprintln!("kleis: dry run; nothing changed. Re-run with --apply (and KLEIS_ADMIN_ACTOR) to migrate.");
        return;
    }
    let actor = std::env::var("KLEIS_ADMIN_ACTOR").unwrap_or_else(|_| {
        die("--apply needs KLEIS_ADMIN_ACTOR (who is doing this; it is audited)")
    });
    if let Some(seed) = unseal_seed().unwrap_or_else(|e| die(&e)) {
        store.unseal(&seed);
    }
    match store.migrate_tenant(&AdminAction::new(actor, "legacy tenant migration"), &legacy, to) {
        Ok(moved) => eprintln!(
            "kleis: moved {} records to tenant {to}. The old root token is still recorded in the audit chain: ROTATE it, and \
             do not configure it again.",
            moved.total()
        ),
        Err(e) => die(&format!("migration failed ({e}); if it printed 'half-way', re-run with the same arguments")),
    }
}

#[cfg(feature = "oidc")]
fn serve_oidc(args: &[String]) {
    let port: u16 = args[3]
        .parse()
        .unwrap_or_else(|_| die("port must be a number"));
    let dir = args[4].clone();
    let issuer = args
        .get(5)
        .cloned()
        .unwrap_or_else(|| format!("http://127.0.0.1:{port}"));
    let admin_token = args.get(6).cloned().unwrap_or_else(|| {
        eprintln!("WARNING: no admin token (arg 5) — management API gated by 'admin'");
        "admin".into()
    });
    let mut store = open_store(&dir);
    // The signing key is generated per start for the demo; a persisted key (load PEM) keeps tokens
    // valid across restarts — the one operational TODO for production.
    let ks = kleis::oidc::Keystore::generate();
    let listener =
        TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|e| die(&format!("bind: {e}")));
    eprintln!("kleis OIDC provider on 127.0.0.1:{port} — issuer={issuer} (replaces Keycloak/Logto/Kanidm/FreeIPA)");
    for conn in listener.incoming() {
        let Ok(mut sock) = conn else { continue };
        let mut buf = vec![0u8; 65536];
        let n = match sock.read(&mut buf) {
            Ok(n) if n > 0 => n,
            _ => continue,
        };
        let resp = match Request::parse(&buf[..n]) {
            Some(req) => {
                let now = now_secs();
                // management API (Keycloak Admin REST / Logto Management) first, then the OIDC wire.
                // `admin_token` doubles as the tenant for both — the accounts the admin API creates
                // are the accounts the OIDC login flow authenticates against.
                match kleis::oidc_wire::handle_admin(&mut store, &admin_token, &req, now) {
                    Some(r) => r,
                    None => {
                        kleis::oidc_wire::handle(&mut store, &ks, &issuer, &admin_token, &req, now)
                    }
                }
            }
            None => kleis::oidc_wire::OidcResponse {
                status: 400,
                content_type: "application/json",
                body: "{\"error\":\"bad request\"}".into(),
                location: None,
                no_store: false,
            },
        };
        let _ = sock.write_all(&resp.write());
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

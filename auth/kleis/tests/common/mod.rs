//! Shared helpers for the integration tests (no external crates: kleis stays zero-dep).
#![allow(dead_code)]

use kleis::{FileAnchor, HeadAnchor, StoreError};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static N: AtomicU64 = AtomicU64::new(0);

/// A unique scratch directory, removed on drop.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> TempDir {
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = std::env::temp_dir().join(format!("kleis-it-{}-{}-{label}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        TempDir(p)
    }
    pub fn path(&self) -> &Path {
        &self.0
    }
    pub fn join(&self, s: &str) -> PathBuf {
        self.0.join(s)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Recursively copy `src` to `dst` (a "volume snapshot" of the data directory).
pub fn copy_dir(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for e in std::fs::read_dir(src).unwrap() {
        let e = e.unwrap();
        let to = dst.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to);
        } else {
            std::fs::copy(e.path(), &to).unwrap();
        }
    }
}

/// A file anchor in its own directory (standing in for a separate volume).
pub fn file_anchor(dir: &Path) -> Arc<FileAnchor> {
    Arc::new(FileAnchor::new(dir.join("anchor")))
}

pub fn anchored(anchor: &Arc<FileAnchor>) -> kleis::StoreOptions {
    kleis::StoreOptions::default().with_anchor(anchor.clone() as Arc<dyn HeadAnchor>)
}

/// Pull the typed error out of an `open` failure.
pub fn store_err(e: &std::io::Error) -> &StoreError {
    e.get_ref()
        .and_then(|i| i.downcast_ref::<StoreError>())
        .expect("a typed StoreError")
}

// ── wire shims for tests that predate tenant roots ─────────────────────────────────────────────────

use kleis::wire::{IssueGate, Request, ResolveGate, Response, ServiceGates, TenantRoots};
use kleis::CredentialStore;

/// Short names the older tests use as tenant AND bearer. Each is a tenant id here; its root token is
/// [`tok_of`]. (The server never derives one from the other: this is a test convenience only.)
pub const TENANTS: &[&str] = &[
    "root", "root-a", "root-b", "rootA", "rootB", "tok", "t", "other",
];

/// The root token of the test tenant `t`: 32+ printable ASCII bytes, never equal to `t`.
pub fn tok_of(t: &str) -> String {
    format!("root-token-of-{t}-0123456789abcdef0123456789abcdef")
}

/// Roots for every name in [`TENANTS`].
pub fn all_roots() -> TenantRoots {
    let mut r = TenantRoots::new();
    for t in TENANTS {
        r.add_token(t, &tok_of(t)).unwrap();
    }
    r
}

/// Rewrite a header value that names a test tenant (`Bearer root-a`, `root-a`) into its real token.
fn with_tokens(req: &Request) -> Request {
    let mut r = req.clone();
    for (k, v) in &mut r.headers {
        let is_auth = k.eq_ignore_ascii_case("authorization");
        let is_vault = k.eq_ignore_ascii_case("x-vault-token");
        let name = if is_auth {
            v.strip_prefix("Bearer ")
        } else if is_vault {
            Some(v.as_str())
        } else {
            None
        };
        if let Some(n) = name.filter(|n| TENANTS.contains(n)) {
            let t = tok_of(n);
            *v = if is_auth { format!("Bearer {t}") } else { t };
        }
    }
    r
}

/// `wire::handle` for tests written when the token was the tenant: the first tenant argument is ignored
/// (the bearer decides), and a bearer that names a test tenant is swapped for that tenant's token.
pub fn handle(s: &mut CredentialStore, _tenant: &str, req: &Request, now: u64) -> Response {
    kleis::wire::handle(s, &all_roots(), &with_tokens(req), now)
}

/// `wire::handle_with` with only a resolve gate, same shim.
pub fn handle_with(
    s: &mut CredentialStore,
    _tenant: &str,
    g: &mut ResolveGate,
    req: &Request,
    now: u64,
) -> Response {
    let mut gates = ServiceGates {
        resolve: std::mem::replace(g, ResolveGate::disabled()),
        issue: IssueGate::disabled(),
    };
    let r = kleis::wire::handle_with(s, &all_roots(), &mut gates, &with_tokens(req), now);
    *g = gates.resolve;
    r
}

//! Shared code for the offline key-administration binaries (`iotadb-list-keys`,
//! `iotadb-revoke-key`). Both open the kleis credential store the way the server does (the
//! exclusive `<dir>/LOCK`), so a running `iotadb-server` refuses them with the library's own
//! "locked by another process" text instead of letting two writers share one directory.
//!
//! Nothing here ever returns key material: the store's key value is written once by
//! `iotadb-mint-key` and only its SHA-256 is stored, so a listing can only expose the
//! non-secret metadata the store already keeps (id, name, scopes, owner, timestamps).

use std::io;
use std::path::Path;

use kleis::{CredentialStore, KeyMeta};

/// Open the credential store at `dir` (exclusive lock; the same single-writer rule as the server).
///
/// # Errors
/// Whatever the store refuses with: a held lock, a corrupt/torn log, a rollback without
/// acknowledgement, or an unreadable directory.
pub fn open(dir: &Path) -> io::Result<CredentialStore> {
    CredentialStore::open(dir)
}

/// The tenant's unrevoked keys, as the store exposes them (revoked keys are omitted, as the
/// store's own `list_keys` documents).
///
/// # Errors
/// The store cannot be opened.
pub fn list(dir: &Path, tenant: &str) -> io::Result<Vec<KeyMeta>> {
    Ok(open(dir)?.list_keys(tenant, None))
}

/// One plain line per key: `<id>\t<name>\t<scope>`, scopes comma-joined. Stable, tab-separated,
/// no header. Never contains key material.
#[must_use]
pub fn plain_lines(keys: &[KeyMeta]) -> String {
    let mut out = String::new();
    for k in keys {
        out.push_str(&k.id);
        out.push('\t');
        out.push_str(&k.name);
        out.push('\t');
        out.push_str(&k.scopes.join(","));
        out.push('\n');
    }
    out
}

/// The same listing as JSON: the tenant plus, per key, the non-secret metadata the store keeps.
/// `expires` is `null` when the key does not expire. Never contains key material.
#[must_use]
pub fn json(tenant: &str, keys: &[KeyMeta]) -> String {
    let keys: Vec<serde_json::Value> = keys
        .iter()
        .map(|k| {
            serde_json::json!({
                "id": k.id,
                "name": k.name,
                "scopes": k.scopes,
                "owner": k.owner,
                "owner_sub": k.owner_sub,
                "created": k.created,
                "expires": k.expires,
                "account_bound": k.account_bound,
            })
        })
        .collect();
    serde_json::json!({ "tenant": tenant, "keys": keys }).to_string()
}

/// What a revoke attempt found, decided against the store before any write.
#[derive(Debug)]
pub enum Revoke {
    /// The key was active in this tenant and is now revoked; `remaining` is the tenant's list after it.
    Revoked {
        name: String,
        remaining: Vec<KeyMeta>,
    },
    /// No key with that id exists in any tenant.
    Unknown,
    /// The id exists, but under another tenant: the store's id index is tenant-prefixed on purpose.
    OtherTenant(String),
    /// The id exists in this tenant and was already revoked: a second revoke is refused, not a no-op.
    AlreadyRevoked { name: String },
}

/// Revoke `id` in `tenant` through the store's own `revoke` call (never by editing files).
///
/// # Errors
/// The store cannot be opened (the lock error carries the library's exact text), or the write fails.
pub fn revoke(dir: &Path, tenant: &str, id: &str) -> io::Result<Revoke> {
    let mut store = open(dir)?;
    match store.key_by_id(id) {
        None => Ok(Revoke::Unknown),
        Some(meta) if meta.tenant != tenant => Ok(Revoke::OtherTenant(meta.tenant)),
        Some(meta) if meta.revoked => Ok(Revoke::AlreadyRevoked { name: meta.name }),
        Some(meta) => {
            let name = meta.name;
            if !store.revoke(tenant, id)? {
                // key_by_id saw the id record, so the tenant-prefixed revoke must see it too.
                return Err(io::Error::other(format!(
                    "the store reported no key {id} in tenant {tenant} after it was found"
                )));
            }
            let remaining = store.list_keys(tenant, None);
            Ok(Revoke::Revoked { name, remaining })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use kleis::{CreateKeyMeta, KeyCheck};

    use super::*;

    static DIRS: AtomicUsize = AtomicUsize::new(0);

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let n = DIRS.fetch_add(1, Ordering::SeqCst);
            let dir = std::env::temp_dir().join(format!(
                "iotadb-key-admin-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("scratch dir");
            Self(dir)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const TENANT: &str = "acme";

    /// Mint through the existing path and return (key value, id).
    fn mint(dir: &Path, tenant: &str, name: &str, scope: &str) -> (String, String) {
        let mut store = CredentialStore::open(dir).expect("kleis");
        let meta = CreateKeyMeta {
            owner_sub: name.to_string(),
            scopes: vec![scope.to_string()],
            ..CreateKeyMeta::default()
        };
        let k = store
            .create_with_meta(tenant, name, name, None, 1, meta)
            .expect("mint");
        (k.key, k.id)
    }

    #[test]
    fn list_shows_the_key_by_name_and_never_the_key_value() {
        let d = Scratch::new("list");
        let (key, id) = mint(d.path(), TENANT, "reader", "iotadb:access");

        let keys = list(d.path(), TENANT).expect("list");
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].id, id);
        assert_eq!(keys[0].name, "reader");
        assert_eq!(keys[0].scopes, vec!["iotadb:access".to_string()]);

        let plain = plain_lines(&keys);
        assert!(plain.contains(&id) && plain.contains("reader") && plain.contains("iotadb:access"));
        let json = json(TENANT, &keys);
        assert!(json.contains(&id) && json.contains("reader"));
        for rendered in [&plain, &json] {
            assert!(
                !rendered.contains(&key),
                "the key value must never be rendered"
            );
        }
        // Another tenant sees nothing of acme's keys.
        assert!(list(d.path(), "other").expect("list").is_empty());
    }

    #[test]
    fn revoke_removes_it_from_the_list_and_the_value_no_longer_authenticates() {
        let d = Scratch::new("revoke");
        let (key, id) = mint(d.path(), TENANT, "gone", "iotadb:access");

        match revoke(d.path(), TENANT, &id).expect("revoke") {
            Revoke::Revoked { name, remaining } => {
                assert_eq!(name, "gone");
                assert!(remaining.is_empty(), "the revoked key is no longer listed");
            }
            other => panic!("expected a revoke, got {other:?}"),
        }
        assert!(list(d.path(), TENANT).expect("list").is_empty());

        // The offline check the store already offers: the value no longer verifies, and says why.
        let store = CredentialStore::open(d.path()).expect("kleis");
        assert_eq!(store.verify_detailed(&key, 0), KeyCheck::Revoked);
        assert!(store.verify(&key, 0).is_none());
    }

    #[test]
    fn a_second_revoke_is_refused_not_silently_repeated() {
        let d = Scratch::new("twice");
        let (_, id) = mint(d.path(), TENANT, "once", "iotadb:access");
        assert!(matches!(
            revoke(d.path(), TENANT, &id).expect("first"),
            Revoke::Revoked { .. }
        ));
        match revoke(d.path(), TENANT, &id).expect("second") {
            Revoke::AlreadyRevoked { name } => assert_eq!(name, "once"),
            other => panic!("expected an already-revoked refusal, got {other:?}"),
        }
    }

    #[test]
    fn unknown_id_and_another_tenants_key_are_distinct_refusals() {
        let d = Scratch::new("refusals");
        let (_, id) = mint(d.path(), "tenant-a", "theirs", "iotadb:access");

        assert!(matches!(
            revoke(d.path(), TENANT, "0123456789abcdef01234567").expect("unknown"),
            Revoke::Unknown
        ));
        match revoke(d.path(), TENANT, &id).expect("other tenant") {
            Revoke::OtherTenant(tenant) => assert_eq!(tenant, "tenant-a"),
            other => panic!("expected an other-tenant refusal, got {other:?}"),
        }
        // The wrong-tenant attempt changed nothing.
        assert_eq!(list(d.path(), "tenant-a").expect("list").len(), 1);
    }

    #[test]
    fn a_locked_registry_is_refused_with_the_library_text() {
        let d = Scratch::new("locked");
        mint(d.path(), TENANT, "held", "iotadb:access");
        // Hold the lock the way the server does: one open store for the life of the test.
        let _held = CredentialStore::open(d.path()).expect("hold the lock");

        for err in [
            list(d.path(), TENANT).expect_err("list must be refused"),
            revoke(d.path(), TENANT, "0123456789abcdef01234567")
                .expect_err("revoke must be refused"),
        ] {
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
            let text = err.to_string();
            assert!(text.contains("locked by another process"), "{text}");
            assert!(text.contains("LOCK"), "{text}");
        }
    }

    #[test]
    fn a_missing_directory_is_created_by_the_store_like_the_server_does() {
        // CredentialStore::open creates the directory durably; an empty tenant then lists as empty.
        let d = Scratch::new("create");
        let nested = d.path().join("new-store");
        assert!(list(&nested, TENANT).expect("list").is_empty());
        assert!(nested.join("LOCK").exists());
    }
}

//! Vended storage credentials, scoped to a storage profile and to one table's location.
//!
//! # The model (lakekeeper's, kept)
//!
//! A table is a **logical name**; the bytes live under a storage location that belongs to a
//! **storage profile**. The caller never holds the catalog's own store credential — the profile's
//! access key and secret are the catalog's, they are read from configuration, they are never
//! serialized, never logged, and never leave this process. What the caller receives instead is a
//! **capability**: an id, a secret minted for this one vend, the single location prefix it is good
//! for, and an expiry. That is the same split lakekeeper makes when it asks an object store for
//! temporary credentials; here the issuer is the catalog itself, because the store it fronts is
//! ours.
//!
//! # What is stored, and what is not
//!
//! The store keeps `sha256(secret)` and the scope ([`crate::store::CredentialRow`]). A reader of
//! the store cannot present anything: the secret exists exactly once, in the response body of the
//! one request that vended it. Revocation is a row removal, and expiry is a comparison against the
//! catalog's clock.
//!
//! # Verification is the seam, not the gateway
//!
//! [`VendingService::verify`] is what the lake's S3 face calls when a request arrives bearing a
//! vended credential: it re-hashes the presented secret, checks it against the row, checks the
//! clock, and checks the requested key against the scope. This crate ships the vending and that
//! check; it does not ship the S3 gateway that calls it, and it does not touch the network.

use std::collections::{BTreeMap, HashMap};

use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::error::{CatalogError, CatalogResult};
use crate::rest::StorageCredential;
use crate::store::{CatalogStore, CredentialRow};

/// The credential a storage profile uses for the catalog's own access. Read from configuration;
/// never serialized, never vended, redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct StoreCredential {
    access_key: String,
    secret_key: String,
}

impl StoreCredential {
    /// Build the profile's own credential.
    #[must_use]
    pub fn new(access_key: impl Into<String>, secret_key: impl Into<String>) -> Self {
        Self {
            access_key: access_key.into(),
            secret_key: secret_key.into(),
        }
    }
}

impl std::fmt::Debug for StoreCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StoreCredential(<redacted>)")
    }
}

/// A storage profile: where a warehouse's objects live and what the catalog uses to reach them.
#[derive(Clone, PartialEq, Eq)]
pub struct StorageProfile {
    /// The name a table's `write.data.storage-profile` (or the warehouse binding) refers to.
    pub name: String,
    /// Bucket.
    pub bucket: String,
    /// Key prefix inside the bucket, e.g. `warehouse`.
    pub root: String,
    /// Object-store host.
    pub endpoint: String,
    pub port: u16,
    pub region: String,
    /// `true` for `http://`, `false` for `https://`.
    pub plain: bool,
    credential: StoreCredential,
}

impl std::fmt::Debug for StorageProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StorageProfile")
            .field("name", &self.name)
            .field("bucket", &self.bucket)
            .field("root", &self.root)
            .field("endpoint", &self.endpoint)
            .field("port", &self.port)
            .field("region", &self.region)
            .field("plain", &self.plain)
            .field("credential", &self.credential)
            .finish()
    }
}

impl StorageProfile {
    /// A profile.
    #[must_use]
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: impl Into<String>,
        bucket: impl Into<String>,
        root: impl Into<String>,
        endpoint: impl Into<String>,
        port: u16,
        region: impl Into<String>,
        plain: bool,
        credential: StoreCredential,
    ) -> Self {
        Self {
            name: name.into(),
            bucket: bucket.into(),
            root: root.into(),
            endpoint: endpoint.into(),
            port,
            region: region.into(),
            plain,
            credential,
        }
    }

    /// The `s3://` root every table of `warehouse` lives under.
    #[must_use]
    pub fn warehouse_root(&self, warehouse: &str) -> String {
        let root = self.root.trim_matches('/');
        if root.is_empty() {
            format!("s3://{}/{warehouse}", self.bucket)
        } else {
            format!("s3://{}/{root}/{warehouse}", self.bucket)
        }
    }

    /// The location of one table.
    #[must_use]
    pub fn table_location(&self, warehouse: &str, namespace: &[String], table: &str) -> String {
        let mut location = self.warehouse_root(warehouse);
        for part in namespace {
            location.push('/');
            location.push_str(part);
        }
        location.push('/');
        location.push_str(table);
        location
    }

    /// The endpoint a client should send its requests to.
    #[must_use]
    pub fn endpoint_url(&self) -> String {
        let scheme = if self.plain { "http" } else { "https" };
        format!("{scheme}://{}:{}", self.endpoint, self.port)
    }

    /// Every piece of the profile's own secret material. The leak assertion in the tests is built
    /// on this, so a new secret field cannot be added without being checked against the wire.
    #[must_use]
    pub fn store_secret_material(&self) -> [&str; 2] {
        [&self.credential.access_key, &self.credential.secret_key]
    }
}

/// A credential the catalog just vended. The secret is here and nowhere else.
#[derive(Clone, PartialEq, Eq)]
pub struct VendedCredential {
    /// The capability id, which is the `access-key-id` the caller presents.
    pub id: String,
    /// The secret, minted for this vend only.
    pub secret: String,
    /// The storage profile it came from.
    pub profile: String,
    /// The one location it is good for.
    pub prefix: String,
    pub issued_ms: i64,
    pub expires_ms: i64,
}

impl std::fmt::Debug for VendedCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VendedCredential")
            .field("id", &self.id)
            .field("secret", &"<redacted>")
            .field("profile", &self.profile)
            .field("prefix", &self.prefix)
            .field("issued_ms", &self.issued_ms)
            .field("expires_ms", &self.expires_ms)
            .finish()
    }
}

/// Why a presented credential was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredError {
    /// No credential with that id was ever issued (or it was revoked).
    #[error("no such credential: {0}")]
    Unknown(String),
    /// The secret does not match the one that was issued.
    #[error("credential secret does not match")]
    BadSecret,
    /// The credential's window has closed.
    #[error("credential expired at {expires_ms} (now {now_ms})")]
    Expired { expires_ms: i64, now_ms: i64 },
    /// The credential is valid, but not for the location asked for.
    #[error("credential scoped to {prefix} does not cover {requested}")]
    OutOfScope { prefix: String, requested: String },
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex(&hasher.finalize())
}

/// Compare two hex digests without an early exit, so a caller cannot time-probe the secret.
fn constant_time_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The vending service: the profiles it can vend from, and how long a vend lives.
#[derive(Debug, Clone, Default)]
pub struct VendingService {
    profiles: BTreeMap<String, StorageProfile>,
    ttl_ms: i64,
}

/// How long a vended credential lives when the configuration does not say.
pub const DEFAULT_TTL_MS: i64 = 60 * 60 * 1000;

impl VendingService {
    /// Build from a set of profiles and a lifetime in seconds.
    #[must_use]
    pub fn new(
        profiles: impl IntoIterator<Item = StorageProfile>,
        ttl_seconds: Option<u64>,
    ) -> Self {
        Self {
            profiles: profiles.into_iter().map(|p| (p.name.clone(), p)).collect(),
            ttl_ms: ttl_seconds
                .map(|s| i64::try_from(s).unwrap_or(3600).saturating_mul(1000))
                .unwrap_or(DEFAULT_TTL_MS),
        }
    }

    /// One profile by name.
    #[must_use]
    pub fn profile(&self, name: &str) -> Option<&StorageProfile> {
        self.profiles.get(name)
    }

    /// The profile a warehouse with no explicit binding falls back to: the first configured one.
    #[must_use]
    pub fn first_profile(&self) -> Option<&StorageProfile> {
        self.profiles.values().next()
    }

    /// The configured lifetime of a vend, in milliseconds.
    #[must_use]
    pub fn ttl_ms(&self) -> i64 {
        self.ttl_ms
    }

    /// Mint a credential for one table, record its hash in the store, and return it.
    ///
    /// The id is a UUIDv7 (ordered, so the store's rows sort by issue time); the secret is 256 bits
    /// of `getrandom` entropy taken through `Uuid::new_v4` twice — `uuid` draws from the OS, and a
    /// v4 has 122 random bits each.
    ///
    /// # Errors
    ///
    /// The credential row could not be made durable.
    pub fn issue(
        &self,
        store: &CatalogStore,
        profile: &StorageProfile,
        warehouse: &str,
        namespace: &[String],
        table: &str,
        now_ms: i64,
    ) -> CatalogResult<VendedCredential> {
        let id = Uuid::now_v7().to_string();
        let secret = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
        let prefix = profile.table_location(warehouse, namespace, table);
        let expires_ms = now_ms.saturating_add(self.ttl_ms);
        let row = CredentialRow {
            id: id.clone(),
            secret_sha256: sha256_hex(&secret),
            profile: profile.name.clone(),
            prefix: prefix.clone(),
            table: format!("{warehouse}/{}/{}", namespace.join("."), table),
            issued_ms: now_ms,
            expires_ms,
        };
        store.put_credential(&row)?;
        Ok(VendedCredential {
            id,
            secret,
            profile: profile.name.clone(),
            prefix,
            issued_ms: now_ms,
            expires_ms,
        })
    }

    /// Check a presented credential: known id, matching secret, inside its window, and in scope
    /// for `location`.
    ///
    /// # Errors
    ///
    /// [`CredError`] naming which of the four checks failed.
    pub fn verify(
        &self,
        store: &CatalogStore,
        id: &str,
        secret: &str,
        location: &str,
        now_ms: i64,
    ) -> Result<(), CredError> {
        let row = store
            .credential(id)
            .ok_or_else(|| CredError::Unknown(id.to_string()))?;
        if !constant_time_eq(&row.secret_sha256, &sha256_hex(secret)) {
            return Err(CredError::BadSecret);
        }
        if now_ms >= row.expires_ms {
            return Err(CredError::Expired {
                expires_ms: row.expires_ms,
                now_ms,
            });
        }
        if !in_scope(&row.prefix, location) {
            return Err(CredError::OutOfScope {
                prefix: row.prefix,
                requested: location.to_string(),
            });
        }
        Ok(())
    }

    /// The wire config an object-store client needs to *present* a vended credential.
    ///
    /// Only the capability travels: its id, its secret, and where to send it. The endpoint is the
    /// catalog's storage endpoint, which is not a secret; the store's own access key and secret are
    /// not in this map and never can be, because they are not fields of [`VendedCredential`].
    #[must_use]
    pub fn wire_config(
        &self,
        profile: &StorageProfile,
        vended: &VendedCredential,
    ) -> HashMap<String, String> {
        HashMap::from([
            ("s3.access-key-id".to_string(), vended.id.clone()),
            ("s3.secret-access-key".to_string(), vended.secret.clone()),
            ("s3.endpoint".to_string(), profile.endpoint_url()),
            ("s3.region".to_string(), profile.region.clone()),
            ("s3.path-style-access".to_string(), "true".to_string()),
        ])
    }

    /// The `StorageCredential` document, scoped to the table's location.
    #[must_use]
    pub fn document(
        &self,
        profile: &StorageProfile,
        vended: &VendedCredential,
    ) -> StorageCredential {
        StorageCredential {
            prefix: vended.prefix.clone(),
            config: self.wire_config(profile, vended),
        }
    }
}

/// Is `location` inside `prefix`? A path containment check, not a string prefix: a credential
/// scoped to `.../main/t` must not cover `.../main/t2`.
#[must_use]
pub fn in_scope(prefix: &str, location: &str) -> bool {
    if location == prefix {
        return true;
    }
    match location.strip_prefix(prefix) {
        Some(rest) => rest.starts_with('/'),
        None => false,
    }
}

/// Every store secret that appears anywhere in `body`.
///
/// The assertion the acceptance criteria need ("the response body carries no secret") has to be a
/// check with teeth, so it is a function and not a one-off string compare: pass every configured
/// profile, get back what leaked.
#[must_use]
pub fn store_secret_leaked<'a>(
    body: &str,
    profiles: impl IntoIterator<Item = &'a StorageProfile>,
) -> Option<(&'a str, String)> {
    for profile in profiles {
        for secret in profile.store_secret_material() {
            if !secret.is_empty() && body.contains(secret) {
                return Some((profile.name.as_str(), secret.to_string()));
            }
        }
    }
    None
}

impl From<CredError> for CatalogError {
    fn from(e: CredError) -> Self {
        match e {
            CredError::Unknown(_) | CredError::BadSecret => Self::Unauthenticated(e.to_string()),
            CredError::Expired { .. } | CredError::OutOfScope { .. } => {
                Self::BadRequest(e.to_string())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile() -> StorageProfile {
        StorageProfile::new(
            "default",
            "warehouse",
            "lake",
            "minio.internal",
            9000,
            "us-east-1",
            true,
            StoreCredential::new("AKIA-STORE", "STORE-SECRET-DO-NOT-LEAK"),
        )
    }

    fn service() -> VendingService {
        VendingService::new([profile()], Some(60))
    }

    #[test]
    fn a_vend_is_scoped_hashed_and_expires() {
        let store = CatalogStore::ephemeral();
        let service = service();
        let profile = service.profile("default").unwrap();
        let vended = service
            .issue(&store, profile, "wh", &["main".to_string()], "t1", 1_000)
            .unwrap();
        assert_eq!(vended.prefix, "s3://warehouse/lake/wh/main/t1");
        assert_eq!(vended.expires_ms, 61_000);

        // What the store holds is the hash, not the secret.
        let row = store.credential(&vended.id).unwrap();
        assert_ne!(row.secret_sha256, vended.secret);
        assert_eq!(row.secret_sha256, sha256_hex(&vended.secret));

        // Right secret, right place, inside the window.
        assert!(service
            .verify(
                &store,
                &vended.id,
                &vended.secret,
                &format!("{}/metadata/x", vended.prefix),
                2_000
            )
            .is_ok());
        // The four refusals.
        assert_eq!(
            service.verify(&store, "nope", "s", "x", 2_000).unwrap_err(),
            CredError::Unknown("nope".into())
        );
        assert_eq!(
            service
                .verify(&store, &vended.id, "wrong", &vended.prefix, 2_000)
                .unwrap_err(),
            CredError::BadSecret
        );
        assert!(matches!(
            service
                .verify(&store, &vended.id, &vended.secret, &vended.prefix, 61_000)
                .unwrap_err(),
            CredError::Expired { .. }
        ));
        assert!(matches!(
            service
                .verify(
                    &store,
                    &vended.id,
                    &vended.secret,
                    "s3://warehouse/lake/wh/main/t2",
                    2_000
                )
                .unwrap_err(),
            CredError::OutOfScope { .. }
        ));
    }

    #[test]
    fn a_sibling_table_whose_name_starts_with_the_scope_is_out_of_scope() {
        assert!(in_scope(
            "s3://b/lake/main/t",
            "s3://b/lake/main/t/metadata/a.json"
        ));
        assert!(in_scope("s3://b/lake/main/t", "s3://b/lake/main/t"));
        assert!(!in_scope("s3://b/lake/main/t", "s3://b/lake/main/t2"));
        assert!(!in_scope("s3://b/lake/main/t", "s3://b/lake/main"));
    }

    #[test]
    fn the_wire_config_carries_the_capability_and_none_of_the_store_credential() {
        let store = CatalogStore::ephemeral();
        let service = service();
        let profile = service.profile("default").unwrap();
        let vended = service
            .issue(&store, profile, "wh", &["main".to_string()], "t1", 0)
            .unwrap();
        let document = service.document(profile, &vended);
        let body = serde_json::to_string(&document).unwrap();
        assert!(body.contains(&vended.id));
        assert_eq!(
            store_secret_leaked(&body, [profile]),
            None,
            "the store credential must not be on the wire: {body}"
        );

        // Negative control: the SAME detector, given a body that does carry the store secret,
        // finds it — so the assertion above is not vacuous.
        let leaked = format!(
            "{}\"s3.secret-access-key\":\"{}\"}}",
            body,
            profile.store_secret_material()[1]
        );
        assert_eq!(
            store_secret_leaked(&leaked, [profile]).map(|(name, _)| name.to_string()),
            Some("default".to_string())
        );
    }

    #[test]
    fn a_revoked_credential_is_unknown() {
        let store = CatalogStore::ephemeral();
        let service = service();
        let profile = service.profile("default").unwrap();
        let vended = service
            .issue(&store, profile, "wh", &["main".to_string()], "t1", 0)
            .unwrap();
        assert!(store.revoke_credential(&vended.id).unwrap());
        assert_eq!(
            service
                .verify(&store, &vended.id, &vended.secret, &vended.prefix, 1)
                .unwrap_err(),
            CredError::Unknown(vended.id.clone())
        );
    }

    #[test]
    fn a_profile_does_not_print_its_secret() {
        let profile = profile();
        let printed = format!("{profile:?}");
        assert!(!printed.contains("STORE-SECRET-DO-NOT-LEAK"), "{printed}");
        assert!(!printed.contains("AKIA-STORE"), "{printed}");
    }
}

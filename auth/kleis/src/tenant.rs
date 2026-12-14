//! **Tenant coordinates are identifiers, never secrets** — detection and migration of legacy stores.
//!
//! Before this change the wire used the root token as BOTH the bearer and the tenant string, so a
//! secret was the key prefix of every record (`id:{root}:…`, `secret:{root}:…`, rel tuples, accounts),
//! it was echoed as `tenant` by `keys.resolve`, and it was copied into audit events. A tenant is now an
//! explicit non-secret id (see [`crate::wire::valid_tenant_id`]) and a root token merely *maps to* one
//! ([`crate::wire::TenantRoots`]).
//!
//! A store written the old way must not be served as if nothing happened, and must not be silently
//! re-tenanted either. So:
//!
//! * [`CredentialStore::scan_tenant_coordinates`] counts, per collection, the records whose tenant
//!   coordinate satisfies a predicate. [`crate::wire::refuse_legacy_store`] feeds it "this string hashes
//!   to a configured root token" and the server **refuses to start** (loudly, with counts, never the
//!   secret) when anything matches.
//! * [`CredentialStore::migrate_tenant`] is the explicit, audited, offline re-tenanting
//!   (`kleis migrate-tenant`). It is idempotent and crash-resumable: a `migrating:` marker in `meta`
//!   makes [`CredentialStore::pending_tenant_migrations`] non-empty (and the server refuse to start)
//!   until a re-run completes it.
//!
//! What cannot be rewritten: the hash-chained audit events (`ev:`) recorded `tenant={legacy token}` in
//! their text; altering them would break the chain. They keep the old value, which is therefore
//! **in the store in clear** and the legacy root token must be treated as compromised and rotated
//! (the migration refuses a new root that equals the legacy one, and the startup scan flags audit
//! hits too).

use crate::epoch::AdminAction;
use crate::kvlog::Op;
use crate::sha256::{hex, sha256};
use crate::{urandom_bytes, CredentialStore, KeyMeta};
use std::io;

/// How much of a tenant's data lives under one tenant coordinate, per collection.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TenantInventory {
    /// `id:` mappings plus `h:` records (a key counts twice: its id mapping and its record).
    pub keys: usize,
    /// Relation tuples.
    pub rel: usize,
    /// Sealed secrets.
    pub secrets: usize,
    /// Secret leases.
    pub leases: usize,
    /// Account fields and tombstones.
    pub accounts: usize,
    /// Session fields, access tokens and one-time codes.
    pub sessions: usize,
}

impl TenantInventory {
    /// Sum over every collection.
    #[must_use]
    pub fn total(&self) -> usize {
        self.keys + self.rel + self.secrets + self.leases + self.accounts + self.sessions
    }
}

/// Every non-empty prefix of `s` that stops right before a `:` — the possible tenant coordinates of a
/// record keyed `{tenant}:{rest}` when the tenant itself might (in a legacy store) contain `:`.
fn colon_prefixes(s: &str) -> impl Iterator<Item = &str> {
    s.match_indices(':')
        .map(move |(i, _)| &s[..i])
        .filter(|p| !p.is_empty())
}

/// The first `|`-separated field of a session/token/code value (its tenant).
fn first_field(v: &str) -> &str {
    v.split('|').next().unwrap_or("")
}

impl CredentialStore {
    /// For each collection, how many records carry a tenant coordinate for which `is_tenant` holds.
    /// `("audit", n)` counts hash-chained events whose text names such a tenant — those can never be
    /// rewritten (see the module docs). Collections with no hit are omitted.
    pub fn scan_tenant_coordinates(
        &self,
        is_tenant: &dyn Fn(&str) -> bool,
    ) -> Vec<(&'static str, usize)> {
        let any_prefix = |s: &str| colon_prefixes(s).any(is_tenant);
        let mut out: Vec<(&'static str, usize)> = Vec::new();
        let mut add = |name: &'static str, n: usize| {
            if n > 0 {
                out.push((name, n));
            }
        };
        let keys = self
            .keys
            .iter()
            .filter(|(k, v)| {
                if let Some(rest) = k.strip_prefix("id:") {
                    rest.rsplit_once(':').is_some_and(|(t, _)| is_tenant(t))
                } else if k.starts_with("h:") {
                    KeyMeta::decode(v).is_some_and(|m| is_tenant(&m.tenant))
                } else {
                    false
                }
            })
            .count();
        add("keys", keys);
        add("rel", self.rel.keys().filter(|k| any_prefix(k)).count());
        add(
            "secrets",
            self.sec
                .keys()
                .filter(|k| k.strip_prefix("secret:").is_some_and(any_prefix))
                .count(),
        );
        add(
            "leases",
            self.lease
                .keys()
                .filter(|k| k.strip_prefix("lease:").is_some_and(any_prefix))
                .count(),
        );
        add(
            "accounts",
            self.accounts
                .keys()
                .filter(|k| {
                    k.strip_prefix("acct:")
                        .or_else(|| k.strip_prefix("gone:"))
                        .is_some_and(any_prefix)
                })
                .count(),
        );
        add(
            "sessions",
            self.sessions
                .iter()
                .filter(|(k, v)| {
                    if k.starts_with("sess:") && k.ends_with(":tenant") {
                        is_tenant(v)
                    } else if k.starts_with("atok:") || k.starts_with("code:") {
                        is_tenant(first_field(v))
                    } else {
                        false
                    }
                })
                .count(),
        );
        add(
            "audit",
            self.meta
                .iter()
                .filter(|(k, v)| {
                    k.starts_with("ev:")
                        && v.split([' ', '\t'])
                            .filter_map(|w| w.strip_prefix("tenant="))
                            .any(is_tenant)
                })
                .count(),
        );
        out
    }

    /// Records under exactly the tenant coordinate `tenant` (which must not contain `:`).
    #[must_use]
    pub fn tenant_inventory(&self, tenant: &str) -> TenantInventory {
        let id_prefix = format!("id:{tenant}:");
        let keys = self
            .keys
            .iter()
            .filter(|(k, v)| {
                k.strip_prefix(&id_prefix)
                    .is_some_and(|id| !id.contains(':'))
                    || (k.starts_with("h:")
                        && KeyMeta::decode(v).is_some_and(|m| m.tenant == tenant))
            })
            .count();
        let pre = format!("{tenant}:");
        let sec_pre = format!("secret:{tenant}:");
        let lease_pre = format!("lease:{tenant}:");
        let acct_pre = format!("acct:{tenant}:");
        let gone_pre = format!("gone:{tenant}:");
        TenantInventory {
            keys,
            rel: self.rel.keys().filter(|k| k.starts_with(&pre)).count(),
            secrets: self.sec.keys().filter(|k| k.starts_with(&sec_pre)).count(),
            leases: self
                .lease
                .keys()
                .filter(|k| k.starts_with(&lease_pre))
                .count(),
            accounts: self
                .accounts
                .keys()
                .filter(|k| k.starts_with(&acct_pre) || k.starts_with(&gone_pre))
                .count(),
            sessions: self
                .sessions
                .iter()
                .filter(|(k, v)| {
                    (k.starts_with("sess:") && k.ends_with(":tenant") && v.as_str() == tenant)
                        || ((k.starts_with("atok:") || k.starts_with("code:"))
                            && first_field(v) == tenant)
                })
                .count(),
        }
    }

    /// Tenant migrations that started and did not finish: `(sha256 of the legacy coordinate, target)`.
    /// A store with a pending migration is half-moved and must not be served; re-run
    /// [`Self::migrate_tenant`] with the same arguments.
    #[must_use]
    pub fn pending_tenant_migrations(&self) -> Vec<(String, String)> {
        self.meta
            .iter()
            .filter_map(|(k, v)| {
                k.strip_prefix("migrating:")
                    .map(|d| (d.to_string(), v.clone()))
            })
            .collect()
    }

    /// Is any key record, or any account, keyed by a tenant containing `:`? Prefix-based moves
    /// ([`Self::migrate_tenant`]) would be ambiguous next to such a tenant, so they refuse.
    fn has_colon_tenants(&self) -> bool {
        self.keys.iter().any(|(k, v)| {
            k.starts_with("h:") && KeyMeta::decode(v).is_some_and(|m| m.tenant.contains(':'))
        }) || !self.nonconforming_accounts().is_empty()
    }

    /// Re-tenant everything stored under the legacy coordinate `from` (the former root token) to the
    /// non-secret id `to`. Explicit, audited, idempotent and resumable; see the module docs.
    ///
    /// Refuses (`InvalidInput`, nothing changed) when: `to` is not a [`crate::wire::valid_tenant_id`];
    /// `from` is empty, equals `to`, or contains `:` (a prefix move would be ambiguous: such stores are
    /// handled by re-issuing keys); another tenant in the store contains `:`; `to` already has data and
    /// no earlier run of THIS migration is pending (never merges into an existing tenant); an account
    /// deletion is still pending. Secrets are re-sealed under the new tenant context, so the store must
    /// be unsealed with the right seed when `from` owns any (`Unsupported` otherwise; a secret that
    /// does not open aborts with `InvalidData`, leaving the pending marker so nothing is served).
    ///
    /// The audit events record the SHA-256 of `from`, never `from`.
    ///
    /// # Errors
    /// As above, plus any I/O failure.
    pub fn migrate_tenant(
        &mut self,
        admin: &AdminAction,
        from: &str,
        to: &str,
    ) -> io::Result<TenantInventory> {
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidInput, m.to_string());
        admin.validate()?;
        if !crate::wire::valid_tenant_id(to) {
            return Err(bad("the target tenant is not a valid tenant id"));
        }
        if from.is_empty() || from == to {
            return Err(bad(
                "the legacy tenant must be non-empty and differ from the target",
            ));
        }
        if from.contains(':') {
            return Err(bad("a legacy tenant containing ':' cannot be moved by prefix; re-issue its keys instead"));
        }
        if self.has_colon_tenants() {
            return Err(bad(
                "another tenant contains ':': a prefix move would be ambiguous",
            ));
        }
        let marker = format!("migrating:{}", hex(&sha256(from.as_bytes())));
        let resuming = self.meta.get(&marker) == Some(to);
        if self.meta.get(&marker).is_some() && !resuming {
            return Err(bad(
                "an unfinished migration of this tenant to a different target exists",
            ));
        }
        if !resuming && self.tenant_inventory(to).total() > 0 {
            return Err(bad("the target tenant already has data; refusing to merge"));
        }
        if self
            .accounts
            .iter()
            .any(|(k, v)| k.starts_with(&format!("gone:{from}:")) && v.starts_with("pending"))
        {
            return Err(bad(
                "an account deletion under the legacy tenant is still pending",
            ));
        }
        let moved = self.tenant_inventory(from);
        if self
            .sec
            .keys()
            .any(|k| k.starts_with(&format!("secret:{from}:")))
            && self.seal.is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the legacy tenant owns secrets: unseal the store (the seed) before migrating",
            ));
        }
        if !resuming {
            self.guard_security_write()?;
            self.security_event(
                "tenant_migration_started",
                &format!(
                    "from_sha256={} to={to} {}",
                    hex(&sha256(from.as_bytes())),
                    admin.detail()
                ),
            )?;
            self.meta.set(&marker, to)?;
        }

        // keys: new id mappings first, then the records, then the old mappings (a crash leaves either
        // both or the new one, and a re-run converges).
        let id_prefix = format!("id:{from}:");
        let mut set: Vec<(String, String)> = Vec::new();
        let mut del: Vec<String> = Vec::new();
        for (k, v) in self.keys.iter() {
            if let Some(id) = k.strip_prefix(&id_prefix).filter(|id| !id.contains(':')) {
                set.push((format!("id:{to}:{id}"), v.clone()));
                del.push(k.clone());
            }
        }
        Self::apply_sets(&mut self.keys, &set)?;
        set.clear();
        for (k, v) in self.keys.iter() {
            if k.starts_with("h:") {
                if let Some(mut m) = KeyMeta::decode(v).filter(|m| m.tenant == from) {
                    m.tenant = to.to_string();
                    set.push((k.clone(), m.encode()));
                }
            }
        }
        Self::apply_sets(&mut self.keys, &set)?;
        Self::apply_dels(&mut self.keys, &del)?;

        // rel / lease / accounts: pure key-prefix renames.
        Self::move_prefix(&mut self.rel, &format!("{from}:"), &format!("{to}:"))?;
        Self::move_prefix(
            &mut self.lease,
            &format!("lease:{from}:"),
            &format!("lease:{to}:"),
        )?;
        Self::move_prefix(
            &mut self.accounts,
            &format!("acct:{from}:"),
            &format!("acct:{to}:"),
        )?;
        // tombstones carry the identity in hex when a deletion was pending; only `done` ones remain here.
        Self::move_prefix(
            &mut self.accounts,
            &format!("gone:{from}:"),
            &format!("gone:{to}:"),
        )?;

        // secrets: re-sealed, because the tenant is part of the seal's key-derivation context.
        let sec_prefix = format!("secret:{from}:");
        let mut resealed: Vec<(String, String)> = Vec::new();
        let mut old: Vec<String> = Vec::new();
        for (k, sealed) in self.sec.iter() {
            let Some(path) = k.strip_prefix(&sec_prefix) else {
                continue;
            };
            let seal = self
                .seal
                .as_ref()
                .ok_or_else(|| io::Error::other("store is sealed"))?;
            let plain = seal
                .open(&format!("{from}:{path}"), sealed)
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "a secret did not open (wrong seed or tampered); nothing further was moved",
                    )
                })?;
            let mut nonce = [0u8; 16];
            nonce.copy_from_slice(&urandom_bytes(16)?);
            resealed.push((
                format!("secret:{to}:{path}"),
                seal.seal(&format!("{to}:{path}"), &plain, &nonce),
            ));
            old.push(k.clone());
        }
        Self::apply_sets(&mut self.sec, &resealed)?;
        Self::apply_dels(&mut self.sec, &old)?;

        // sessions, access tokens, one-time codes.
        let mut set: Vec<(String, String)> = Vec::new();
        for (k, v) in self.sessions.iter() {
            if k.starts_with("sess:") && k.ends_with(":tenant") && v == from {
                set.push((k.clone(), to.to_string()));
            } else if (k.starts_with("atok:") || k.starts_with("code:")) && first_field(v) == from {
                set.push((k.clone(), format!("{to}{}", &v[from.len()..])));
            }
        }
        Self::apply_sets(&mut self.sessions, &set)?;

        #[cfg(feature = "columnar")]
        {
            self.idx = iotadb::Db::new();
            self.rebuild_columnar_index();
        }
        self.guard_security_write()?;
        let n = self.security_event(
            "tenant_migration_completed",
            &format!(
                "from_sha256={} to={to} moved={} {}",
                hex(&sha256(from.as_bytes())),
                moved.total(),
                admin.detail()
            ),
        )?;
        self.meta.del(&marker)?;
        self.complete_mutation(n)?;
        Ok(moved)
    }

    fn apply_sets(log: &mut crate::kvlog::Kvlog, sets: &[(String, String)]) -> io::Result<()> {
        for chunk in sets.chunks(256) {
            let ops: Vec<Op<'_>> = chunk.iter().map(|(k, v)| Op::Set(k, v)).collect();
            log.apply(&ops)?;
        }
        Ok(())
    }

    fn apply_dels(log: &mut crate::kvlog::Kvlog, dels: &[String]) -> io::Result<()> {
        for chunk in dels.chunks(256) {
            let ops: Vec<Op<'_>> = chunk.iter().map(|k| Op::Del(k)).collect();
            log.apply(&ops)?;
        }
        Ok(())
    }

    /// Rename every key starting with `from_prefix` to start with `to_prefix` (value kept): all new keys
    /// are written before any old one is deleted.
    fn move_prefix(
        log: &mut crate::kvlog::Kvlog,
        from_prefix: &str,
        to_prefix: &str,
    ) -> io::Result<()> {
        let moved: Vec<(String, String, String)> = log
            .iter()
            .filter_map(|(k, v)| {
                k.strip_prefix(from_prefix)
                    .map(|rest| (k.clone(), format!("{to_prefix}{rest}"), v.clone()))
            })
            .collect();
        let sets: Vec<(String, String)> = moved
            .iter()
            .map(|(_, n, v)| (n.clone(), v.clone()))
            .collect();
        let dels: Vec<String> = moved.into_iter().map(|(k, _, _)| k).collect();
        Self::apply_sets(log, &sets)?;
        Self::apply_dels(log, &dels)
    }
}

//! **kleis — the credential plane on iotadb.** (κλείς, "key")
//!
//! Unkey (API keys) and OpenBao/Vault (secrets) are the **same shape**: `kv (a keyed record) + rel
//! (the policy graph) + fold (ratelimit / lease)`. They differ only in the applicative — what the
//! value is and how it's gated. So they are not two services; they are two **faces of one engine** on
//! iotadb's `.kvlog` (`kvlog.rs`, byte-identical to `Iotadb.lean §3`) + the rel tuple format
//! (`Iotadb.lean §5`, `{object}#{relation}`).
//!
//! **This landing: the API-key face (Unkey).** Fully correct without at-rest encryption — keys are
//! high-entropy random tokens, the store holds only `sha256(key)` (`sha256.rs`), so a store leak
//! yields no usable key. The faces:
//!   * **create / verify / revoke** — the `kv` face: `sha256(key) → meta`, last-write-wins; revoke is
//!     a monotone write (the `aim-revocation` pattern); expiry is a `now` comparison.
//!   * **permissions** — the `rel` face: `key:{id}#perm @ {perm}`, exactly iotadb's relation tuples.
//!   * **ratelimit** — the `fold` face: the B/U accumulator over `{id}:{window}` (the window is the
//!     time coordinate, the streaming law — count the request stream, never re-scan).
//!
//! **Next layer: the secrets face (OpenBao).** The SAME engine — `secret:{path} → sealed value`,
//! `rel` for read policy, the `fold` for lease/TTL — plus a **seal**. The framework's stance is that
//! block ciphers collapse and only the OTP/keystream is secure (`WebCipher`), so the seal is an
//! OTP-keystream from the master **Seed** (unseal = reseed) — built deliberately, not hand-rolled
//! here. Left to the next pass so this one ships correct rather than crypto-shaped.
//!
//! Subsumes: `Tasmanian-Cloud/.../ansible-roles/unkey` + `compose/unkey` (the deployed Unkey), and
//! the credential half of `secrets-deploy` / `tascloud-account-provisioner`. Zero-dep, one binary.
//!
//! No FFI, no `unsafe` — `forbid`, not just absent, so a later dependency can't reintroduce it
//! silently. The default feature set (this file, `kvlog`/`rel`/`seal`/`json`/`sha256`) builds clean
//! for `wasm32-unknown-unknown` and `wasm32-wasip1` (the latter with `Kvlog`'s real file I/O
//! actually functional at runtime, via WASI's capability-scoped filesystem).
//!
//! **The `columnar` feature: iotadb's third face.** kv + rel are two of iotadb's three sections
//! (`Iotadb.lean §3`/`§5`); the third — columnar STORE/SELECT/FOLD — is now reachable too, via
//! `iotadb`'s typed `Db` over `wirefold::Table` ([`CredentialStore::accounts_by_tenant`],
//! [`CredentialStore::account_counts_by_tenant`]). The `.kvlog` stays the durable store; the
//! columnar `Db` is an in-memory index mirroring it, rebuilt at `open()` and kept in sync on
//! write — real typed `filter`/`group_sum` where kv alone could only do ad-hoc key-prefix scans.

//!
//! **Hardening (what a restore, a crash or a second process can and cannot do).** See the README's
//! "Backup, restore and rollback" section. In short: every append is fsynced ([`kvlog`]); a corrupt or
//! torn log is refused rather than skipped; exactly one process owns a directory ([`lock`]); revocation
//! relations only move forward ([`rel::delete`]); a persisted [`CredentialStore::epoch`] counts every
//! security-relevant write and is published to an external [`anchor::HeadAnchor`] so a restore from an
//! older snapshot is detected and refused unless acknowledged ([`epoch`]); deleting an account cascades
//! to its keys, sessions, tokens, codes and tuples.

#![forbid(unsafe_code)]

pub mod anchor;
pub mod crypto;
pub mod epoch;
pub mod error;
pub mod fold;
pub mod json;
pub mod kvlog;
pub mod lock;
#[cfg(feature = "oidc")]
pub mod oidc;
#[cfg(feature = "oidc")]
pub mod oidc_wire;
pub mod rel;
pub mod seal;
pub mod sha256;
pub mod tenant;
pub mod wire;

// Phase 2.1 slice 2/2: `kleis::Seal` is the platform auth path's master-key
// derivation. Re-export so ai-gateway's auth.rs can write `kleis::Seal` directly
// instead of digging through the module path.
pub use seal::Seal;

pub use anchor::{FileAnchor, HeadAnchor};
pub use epoch::{AdminAction, AnchorPolicy, AnchorStatus, AuditEvent, StoreOptions};
pub use error::{AnchorUnavailable, MonotoneViolation, StoreError};

use epoch::{EpochState, Intent, LogId};
use kvlog::{Kvlog, KvlogError, Op, RepairReport};
use lock::DirLock;
#[allow(unused_imports)]
use seal::Seal as _SealInternal;
use std::path::Path;

/// A freshly minted key — the plaintext is shown exactly once (only its hash is stored).
#[derive(Debug, Clone)]
pub struct NewKey {
    pub key: String,
    pub id: String,
}

/// What's stored per key (the `kv` value), keyed by `sha256(key)`. `tenant` is the multi-tenancy
/// coordinate — the same `ns` `Iotadb.lean §5`'s rel API takes, carried on the value here since
/// the hash itself (high-entropy, presented by the caller) is the addressing and needs no prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyMeta {
    pub id: String,
    pub tenant: String,
    pub owner: String,
    pub owner_sub: String,
    pub name: String,
    pub created: u64,
    pub expires: Option<u64>,
    pub revoked: bool,
    pub scopes: Vec<String>,
    pub rate_limit: Option<KeyRateLimit>,
    /// The key is bound to the account `owner_sub`: it verifies only while that account exists and is
    /// active. (Unbound keys — machine keys with no account — still die with a deleted/disabled one.)
    pub account_bound: bool,
    /// The store epoch at which this metadata was produced by `verify`/`list_keys` (not persisted;
    /// 0 on a raw decode). Callers that cache a verdict can compare it with [`CredentialStore::epoch`]:
    /// any later security-relevant write raises the epoch.
    pub epoch: u64,
}

/// Per-key token bucket settings carried through the API-key face.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyRateLimit {
    pub tokens: u32,
    pub refill_rate: u32,
    pub refill_interval: u32,
}

/// Optional metadata for key creation. The core API stays small (`create` still exists); callers
/// that need the portal/API surface use this to persist scopes and rate-limit configuration in the
/// same kv value as the key identity.
#[derive(Debug, Clone, Default)]
pub struct CreateKeyMeta {
    pub owner_sub: String,
    pub scopes: Vec<String>,
    pub rate_limit: Option<KeyRateLimit>,
    /// Bind the key to the account `owner_sub` (which must exist and be active at creation).
    pub account_bound: bool,
}

/// Why a presented API key was (not) accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyCheck {
    Valid(KeyMeta),
    /// No such key (or its record is unreadable — fail closed).
    Unknown,
    Revoked,
    Expired,
    /// Minted before an acknowledged rollback and not re-issued/re-attested since.
    Quarantined,
    /// The owning account is missing (bound keys), disabled, deleted or quarantined.
    AccountInactive(AccountState),
}

impl KeyCheck {
    /// The metadata iff the key is valid.
    #[must_use]
    pub fn valid(self) -> Option<KeyMeta> {
        match self {
            KeyCheck::Valid(m) => Some(m),
            _ => None,
        }
    }

    /// A stable machine-readable reason (Unkey-style codes).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            KeyCheck::Valid(_) => "VALID",
            KeyCheck::Unknown => "NOT_FOUND",
            KeyCheck::Revoked => "REVOKED",
            KeyCheck::Expired => "EXPIRED",
            KeyCheck::Quarantined => "QUARANTINED",
            KeyCheck::AccountInactive(_) => "ACCOUNT_INACTIVE",
        }
    }
}

/// The lifecycle state of an account, as the verifiers see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountState {
    Active,
    /// No such account (never created).
    Missing,
    /// `disable_account` — reversible only through the audited admin path.
    Disabled,
    /// `delete_account` ran (tombstoned until the same name is re-created).
    Deleted,
    /// Created before an acknowledged rollback and not re-attested since.
    Quarantined,
}

/// A verified session, stamped with the epoch it was verified at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub tenant: String,
    pub user: String,
    pub epoch: u64,
}

/// Value prefix of an account's `disabled` marker while its session purge is still owed (the rest is
/// `{hex tenant}:{hex username}`). The settled value is `1`.
const DISABLE_PURGE_PENDING: &str = "purge:";

/// Fields that end up inside `|`-joined records must not be able to shift the field boundaries or
/// break the line framing.
fn check_field(what: &str, v: &str) -> std::io::Result<()> {
    if v.chars().any(|c| c == '|' || c.is_control()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{what} may not contain '|' or control characters"),
        ));
    }
    Ok(())
}

/// Tenant and username become `:`-delimited key coordinates; the cascading operations (which scan by
/// prefix) refuse a name that could alias another coordinate.
fn check_ident(tenant: &str, username: &str) -> std::io::Result<()> {
    if tenant.is_empty() || username.is_empty() || tenant.contains(':') || username.contains(':') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "tenant and username must be non-empty and must not contain ':'",
        ));
    }
    Ok(())
}

fn hex_of(s: &str) -> String {
    sha256::hex(s.as_bytes())
}

fn unhex(s: &str) -> Option<String> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..s.len() / 2)
        .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
        .collect();
    String::from_utf8(bytes?).ok()
}

pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

impl KeyMeta {
    fn encode(&self) -> String {
        format!(
            "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            self.id,
            self.tenant,
            self.owner,
            self.owner_sub,
            self.name,
            self.created,
            self.expires.map(|e| e.to_string()).unwrap_or_default(),
            if self.revoked { 1 } else { 0 },
            self.scopes.join(","),
            self.rate_limit
                .as_ref()
                .map(|r| r.tokens.to_string())
                .unwrap_or_default(),
            self.rate_limit
                .as_ref()
                .map(|r| r.refill_rate.to_string())
                .unwrap_or_default(),
            self.rate_limit
                .as_ref()
                .map(|r| r.refill_interval.to_string())
                .unwrap_or_default(),
            if self.account_bound { "1" } else { "" },
        )
    }
    fn decode(s: &str) -> Option<KeyMeta> {
        let f: Vec<&str> = s.split('|').collect();
        let expanded = f.len() >= 8;
        let name_idx = if expanded { 4 } else { 3 };
        let created_idx = if expanded { 5 } else { 4 };
        let expires_idx = if expanded { 6 } else { 5 };
        let revoked_idx = if expanded { 7 } else { 6 };
        let created: u64 = f.get(created_idx)?.parse().ok()?;
        let expires = match *f.get(expires_idx)? {
            "" => None,
            raw => Some(raw.parse().ok()?),
        };
        let scopes = f
            .get(8)
            .copied()
            .unwrap_or("")
            .split(',')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        let rate_limit = match (f.get(9), f.get(10), f.get(11)) {
            (Some(tokens), Some(refill_rate), Some(refill_interval))
                if !tokens.is_empty() && !refill_rate.is_empty() && !refill_interval.is_empty() =>
            {
                Some(KeyRateLimit {
                    tokens: tokens.parse().ok()?,
                    refill_rate: refill_rate.parse().ok()?,
                    refill_interval: refill_interval.parse().ok()?,
                })
            }
            _ => None,
        };
        Some(KeyMeta {
            id: f.first()?.to_string(),
            tenant: f.get(1)?.to_string(),
            owner: f.get(2)?.to_string(),
            owner_sub: if expanded {
                f.get(3).copied().unwrap_or("")
            } else {
                f.get(2).copied().unwrap_or("")
            }
            .to_string(),
            name: f.get(name_idx).map_or("", |v| *v).to_string(),
            created,
            expires,
            revoked: *f.get(revoked_idx)? == "1",
            scopes,
            rate_limit,
            account_bound: f.get(12).copied() == Some("1"),
            epoch: 0,
        })
    }
    fn is_valid_at(&self, now: u64) -> bool {
        !self.revoked && self.expires.is_none_or(|e| now < e)
    }
}

/// The credential store — every face over one directory, tenant-scoped by key prefix (the same
/// coordinate `Iotadb.lean §5`'s rel API calls `ns`).
pub struct CredentialStore {
    keys: Kvlog,  // h:{hash}→meta ; id:{tenant}:{id}→hash ; gen:{hash}→platform generation
    rel: Kvlog, // key:{id}#perm / secret:{path}#read / group:{g}#member → space-joined subjects (tenant-prefixed by rel.rs)
    rl: Kvlog,  // {id}:{window} → count
    sec: Kvlog, // secret:{tenant}:{path} → sealed value
    lease: Kvlog, // lease:{tenant}:{path} → expiry
    seal: Option<Seal>, // the master Seed once unsealed (None = sealed) — one seal for the whole store, like Vault's own unseal-key-per-cluster (namespaces share it; only the secret PATH is tenant-scoped)
    accounts: Kvlog, // acct:{tenant}:{user}:{field} → the identity GET ; gone:{tenant}:{user} → deletion tombstone
    sessions: Kvlog, // sess:{hash(token)}:tenant|user|exp ; code:{code} ; atok:{hash}
    meta: Kvlog,     // id / epoch / head / gen / ev:{epoch} audit chain / rolled_back_from:{epoch}
    pub(crate) st: EpochState,
    repairs: Vec<RepairReport>,
    perm_fixes: Vec<kvlog::PermFix>,
    // The columnar face: an in-memory `iotadb::Db` mirroring `accounts`, rebuilt from the .kvlog
    // at `open()` and kept in sync on write. `accounts` (the .kvlog) stays the durable source of
    // truth; `idx` exists only to give `filter`/`group_sum` a real typed table to read.
    #[cfg(feature = "columnar")]
    idx: iotadb::Db,
    // Declared last so it is dropped (released) after every log handle is closed.
    _lock: Option<DirLock>,
}

/// A resolved account (the value behind the identity GET).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "columnar", derive(wirefold::Collapse))]
pub struct Account {
    pub tenant: String,
    pub username: String,
    pub email: String,
    pub name: String,
}

/// The columnar face's row shape for [`Account`] — key = `{tenant}:{username}` (the same pair
/// [`CredentialStore::account`] takes), so a lookup, a `filter` by tenant, or a `group_sum` all
/// read the one `iotadb::Table` [`CredentialStore::idx`] mirrors the `.kvlog` accounts into.
#[cfg(feature = "columnar")]
impl iotadb::Model for Account {
    type Key = String;
    const TABLE: &'static str = "accounts";
    fn key(&self) -> String {
        format!("{}:{}", self.tenant, self.username)
    }
    fn decode(bytes: &[u8]) -> Vec<Self> {
        Self::collapse_decode(bytes)
    }
}

/// Poll a `iotadb::Db` future to completion synchronously — its bodies are in-memory and complete
/// on first poll (`iotadb`'s own doc comment), so a no-op waker is exactly enough, no runtime
/// dependency needed (kleis stays zero-dep even with `columnar` on).
#[cfg(feature = "columnar")]
fn block_on<F: std::future::Future>(fut: F) -> F::Output {
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};
    struct Noop;
    impl Wake for Noop {
        fn wake(self: Arc<Self>) {}
    }
    let waker = Waker::from(Arc::new(Noop));
    let mut cx = Context::from_waker(&waker);
    let mut fut = Box::pin(fut);
    loop {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
    }
}

/// An authorization code's grant (the value behind the one-time code GET).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OidcCode {
    pub tenant: String,
    pub user: String,
    pub client: String,
    pub redirect: String,
    pub nonce: String,
    pub challenge: String, // PKCE code_challenge (S256), empty if none
}

pub(crate) fn urandom_bytes(n: usize) -> std::io::Result<Vec<u8>> {
    // Through the installed provider. The current AWS-LC candidate is not matched to CMVP #5595;
    // `required` refuses it and `permitted` explicitly keeps the system CSPRNG.
    crate::crypto::random_bytes(n)
}
pub(crate) fn urandom_hex(n: usize) -> std::io::Result<String> {
    Ok(sha256::hex(&urandom_bytes(n)?))
}

impl CredentialStore {
    /// Open the store with the strict defaults: refuse a corrupt or torn log (typed error naming file
    /// and offset), take the exclusive `<dir>/LOCK` (a second process gets a clear error), no anchor.
    /// The typed [`StoreError`] is recoverable from the `io::Error` via `get_ref().downcast_ref`.
    ///
    /// # Errors
    /// Everything [`Self::open_with`] can refuse, as an `io::Error`.
    pub fn open(dir: impl AsRef<Path>) -> std::io::Result<Self> {
        Self::open_with(dir, StoreOptions::default()).map_err(Into::into)
    }

    /// Open with explicit [`StoreOptions`] — repair, external head anchor and its policy, rollback
    /// acknowledgement, extra monotone relations.
    ///
    /// # Errors
    /// [`StoreError`]: corrupt/torn log, lock held elsewhere, rollback detected without
    /// acknowledgement, anchor divergence/absence/unreadability.
    pub fn open_with(dir: impl AsRef<Path>, opts: StoreOptions) -> Result<Self, StoreError> {
        let dir = dir.as_ref();
        let lock = match DirLock::acquire(dir) {
            Ok(l) => Some(l),
            Err(StoreError::LockUnsupported { .. }) if opts.allow_unlocked => None,
            Err(e) => return Err(e),
        };
        let mut repairs: Vec<RepairReport> = Vec::new();
        let mut perm_fixes: Vec<kvlog::PermFix> = lock
            .as_ref()
            .map(|l| l.perm_fixes().to_vec())
            .unwrap_or_default();
        let mut open = |coll: &str| -> Result<Kvlog, KvlogError> {
            let log = if opts.repair {
                let (log, report) = Kvlog::open_repairing(dir, coll)?;
                repairs.extend(report);
                log
            } else {
                Kvlog::open(dir, coll)?
            };
            perm_fixes.extend(log.perm_fixes().iter().cloned());
            Ok(log)
        };
        let keys = open("keys")?;
        let rel = open("rel")?;
        let rl = open("rl")?;
        let sec = open("sec")?;
        let lease = open("lease")?;
        let accounts = open("accounts")?;
        let sessions = open("sessions")?;
        let mut meta = open("meta")?;
        let st = EpochState::load(&mut meta, &opts)?;
        let mut store = Self {
            keys,
            rel,
            rl,
            sec,
            lease,
            seal: None,
            accounts,
            sessions,
            meta,
            st,
            repairs,
            perm_fixes,
            #[cfg(feature = "columnar")]
            idx: iotadb::Db::new(),
            _lock: lock,
        };
        // A scheduled mass invalidation is finished FIRST: it is idempotent, only ever deletes, and a
        // crash during an acknowledged rollback must not leave the store unopenable before it runs.
        store.resume_pending_invalidation()?;
        // The latest event's journaled mutation is replayed only if the anchor had seen that event
        // (otherwise the caller was never told it succeeded); decided BEFORE reconcile catches the
        // anchor up.
        let anchored = store.intent_was_anchored()?;
        store.reconcile(&opts)?;
        store.replay_pending_intent(anchored)?;
        store.resume_pending_deletions()?;
        store.resume_pending_disables()?;
        store.finish_pending_mutation()?;
        #[cfg(feature = "columnar")]
        store.rebuild_columnar_index();
        Ok(store)
    }

    /// Seed [`Self::idx`] from every account currently in the `.kvlog` — called once at `open()`,
    /// since the columnar `Db` starts empty but the durable store may not.
    #[cfg(feature = "columnar")]
    fn rebuild_columnar_index(&mut self) {
        for (tenant, username) in self.all_tenant_username_pairs() {
            if let Some(acct) = self.account(&tenant, &username) {
                block_on(self.idx.create(acct));
            }
        }
    }

    /// Every `(tenant, username)` pair with an account record, across every tenant — the same
    /// `acct:{tenant}:{username}:hash` key shape [`Self::list_accounts`] scans, but unscoped. Splits
    /// on the LAST `:` before `:hash`, matching the codebase's existing convention that `username`
    /// itself never contains `:` (only `tenant` is ever used as a plain prefix elsewhere).
    #[cfg(feature = "columnar")]
    fn all_tenant_username_pairs(&self) -> Vec<(String, String)> {
        self.accounts
            .keys()
            .filter_map(|k| {
                k.strip_prefix("acct:")
                    .and_then(|r| r.strip_suffix(":hash"))
            })
            .filter_map(|mid| mid.rsplit_once(':'))
            .map(|(tenant, username)| (tenant.to_string(), username.to_string()))
            .collect()
    }

    /// Mint a key within `tenant`, for `owner`, named `name`, optionally expiring `ttl_secs` after
    /// `now`. Returns the plaintext (shown once) and the id; only `sha256(key)` is persisted. `id`
    /// lookups are tenant-prefixed so revoking requires knowing both tenant and id — an id from
    /// tenant A can't be guessed to revoke a key in tenant B.
    pub fn create(
        &mut self,
        tenant: &str,
        owner: &str,
        name: &str,
        ttl_secs: Option<u64>,
        now: u64,
    ) -> std::io::Result<NewKey> {
        self.create_with_meta(tenant, owner, name, ttl_secs, now, CreateKeyMeta::default())
    }

    /// Mint a key with caller-visible metadata. This is the portal-facing API-key path: `owner`
    /// remains the tenant/application owner id, while `owner_sub`, `scopes`, and `rate_limit` are
    /// metadata that list/verify can return without a second storage system.
    ///
    /// # Errors
    /// `InvalidInput` for a field with `|`/control characters (it would shift the record's fields) or
    /// for `account_bound` without an active account; otherwise any I/O failure.
    pub fn create_with_meta(
        &mut self,
        tenant: &str,
        owner: &str,
        name: &str,
        ttl_secs: Option<u64>,
        now: u64,
        key_meta: CreateKeyMeta,
    ) -> std::io::Result<NewKey> {
        let owner_sub = if key_meta.owner_sub.is_empty() {
            owner.to_string()
        } else {
            key_meta.owner_sub
        };
        check_field("tenant", tenant)?;
        check_field("owner", owner)?;
        check_field("owner_sub", &owner_sub)?;
        check_field("name", name)?;
        for s in &key_meta.scopes {
            check_field("scope", s)?;
            if s.contains(',') {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "scope may not contain ','",
                ));
            }
        }
        if key_meta.account_bound && self.account_state(tenant, &owner_sub) != AccountState::Active
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "an account-bound key needs an existing, active account",
            ));
        }
        let key = format!("tc_{}", &urandom_hex(20)?[..32]);
        let id = urandom_hex(12)?[..24].to_string();
        let hash = sha256::sha256_hex(key.as_bytes());
        let meta = KeyMeta {
            id: id.clone(),
            tenant: tenant.to_string(),
            owner: owner.to_string(),
            owner_sub,
            name: name.to_string(),
            created: now,
            expires: ttl_secs.map(|t| now + t),
            revoked: false,
            scopes: key_meta.scopes,
            rate_limit: key_meta.rate_limit,
            account_bound: key_meta.account_bound,
            epoch: 0,
        };
        // One durable batch; `h:` (the record `verify` looks up) is last, so a torn write can only
        // leave an unreachable id/gen record, never a verifiable key without its generation stamp.
        let (idkey, hkey, genkey) = (
            format!("id:{tenant}:{id}"),
            format!("h:{hash}"),
            format!("gen:{hash}"),
        );
        let (enc, gen_s) = (meta.encode(), self.st.gen.to_string());
        let mut ops: Vec<Op<'_>> = Vec::new();
        if self.st.gen > 0 {
            ops.push(Op::Set(&genkey, &gen_s));
        }
        ops.push(Op::Set(&idkey, &hash));
        ops.push(Op::Set(&hkey, &enc));
        self.keys.apply(&ops)?;
        Ok(NewKey { key, id })
    }

    /// The generation a key was minted/re-attested at (absent = 0).
    fn key_gen(&self, hash: &str) -> u64 {
        self.keys
            .get(&format!("gen:{hash}"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }

    /// Verify a presented key at time `now` and say why not if not. `Valid` iff the key exists, is not
    /// revoked, has not expired, was not minted before an acknowledged rollback, and its owning
    /// account (`owner_sub`) is not disabled/deleted (and, for an account-bound key, exists).
    #[must_use]
    pub fn verify_detailed(&self, key: &str, now: u64) -> KeyCheck {
        let hash = sha256::sha256_hex(key.as_bytes());
        let Some(mut meta) = self
            .keys
            .get(&format!("h:{hash}"))
            .and_then(KeyMeta::decode)
        else {
            return KeyCheck::Unknown;
        };
        if meta.revoked {
            return KeyCheck::Revoked;
        }
        if !meta.is_valid_at(now) {
            return KeyCheck::Expired;
        }
        if self.key_gen(&hash) < self.st.gen {
            return KeyCheck::Quarantined;
        }
        match self.account_state(&meta.tenant, &meta.owner_sub) {
            AccountState::Active => {}
            AccountState::Missing if !meta.account_bound => {}
            other => return KeyCheck::AccountInactive(other),
        }
        meta.epoch = self.st.epoch;
        KeyCheck::Valid(meta)
    }

    /// The tenant a presented key belongs to, whatever its state (`None` if unknown). For callers
    /// that must decide how much to reveal about a non-valid key.
    #[must_use]
    pub fn key_tenant(&self, key: &str) -> Option<String> {
        let hash = sha256::sha256_hex(key.as_bytes());
        self.keys
            .get(&format!("h:{hash}"))
            .and_then(KeyMeta::decode)
            .map(|m| m.tenant)
    }

    /// Verify a presented key at time `now` — the `kv` GET + expiry/revoked gate + the owning-account
    /// and rollback-quarantine checks. `Some(meta)` iff valid; `meta.tenant` tells the caller which
    /// tenant it belongs to (the presented key itself is the addressing — no separate tenant
    /// parameter needed here, same as a real bearer credential) and `meta.epoch` the store epoch the
    /// verdict was made at.
    #[must_use]
    pub fn verify(&self, key: &str, now: u64) -> Option<KeyMeta> {
        self.verify_detailed(key, now).valid()
    }

    /// List keys in a tenant, optionally narrowed by the caller-facing owner id. Revoked keys are
    /// omitted; revocation remains a monotone write and the old value stays in the AOF history.
    #[must_use]
    pub fn list_keys(&self, tenant: &str, owner: Option<&str>) -> Vec<KeyMeta> {
        let prefix = format!("id:{tenant}:");
        let mut out: Vec<KeyMeta> = self
            .keys
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .filter_map(|k| self.keys.get(k))
            .filter_map(|hash| self.keys.get(&format!("h:{hash}")))
            .filter_map(KeyMeta::decode)
            .filter(|meta| !meta.revoked)
            .filter(|meta| owner.is_none_or(|owner| meta.owner == owner))
            .map(|mut meta| {
                meta.epoch = self.st.epoch;
                meta
            })
            .collect();
        out.sort_by(|a, b| b.created.cmp(&a.created).then_with(|| a.id.cmp(&b.id)));
        out
    }

    /// The metadata for key `id`, whichever tenant owns it, revoked keys included.
    ///
    /// This is the offline-administration read behind the `iotadb-revoke-key` tool: the id index is
    /// tenant-prefixed on purpose (revoking needs both tenant and id), so a tool that must tell an
    /// unknown id from another tenant's key from an already-revoked one needs one unscoped lookup.
    /// No online route calls it; the HTTP face keeps treating another tenant's id as not found.
    #[must_use]
    pub fn key_by_id(&self, id: &str) -> Option<KeyMeta> {
        let idkey: &str = self
            .keys
            .keys()
            .filter(|k| k.starts_with("id:"))
            .find(|k| k.rsplit_once(':').is_some_and(|(_, found)| found == id))?;
        let hash = self.keys.get(idkey)?;
        let mut meta = KeyMeta::decode(self.keys.get(&format!("h:{hash}"))?)?;
        meta.epoch = self.st.epoch;
        Some(meta)
    }

    /// Keys in `tenant` that exist and are not revoked but are quarantined by an acknowledged
    /// rollback (they do not verify until re-issued or [`Self::reattest_key`]ed).
    #[must_use]
    pub fn quarantined_keys(&self, tenant: &str) -> Vec<KeyMeta> {
        let prefix = format!("id:{tenant}:");
        self.keys
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .filter_map(|(_, hash)| {
                let meta = KeyMeta::decode(self.keys.get(&format!("h:{hash}"))?)?;
                (!meta.revoked && self.key_gen(hash) < self.st.gen).then_some(meta)
            })
            .collect()
    }

    /// Revoke a key by id within `tenant` — a monotone write (the value can only become more
    /// restricted). Bumps the epoch (once; revoking an already-revoked key changes nothing).
    pub fn revoke(&mut self, tenant: &str, id: &str) -> std::io::Result<bool> {
        let Some(hash) = self
            .keys
            .get(&format!("id:{tenant}:{id}"))
            .map(str::to_string)
        else {
            return Ok(false);
        };
        let hkey = format!("h:{hash}");
        let Some(mut meta) = self.keys.get(&hkey).and_then(KeyMeta::decode) else {
            return Ok(false);
        };
        if meta.revoked {
            return Ok(true);
        }
        self.guard_security_write()?;
        // Journal first, then act (see `security_mutation`): the revocation can never be durable without
        // its epoch event — and the anchor — already being so, and a crash before it lands is replayed.
        meta.revoked = true;
        let n = self.security_mutation(
            "key_revoked",
            &format!("tenant={tenant} id={id}"),
            &Intent::set(LogId::Keys, hkey, meta.encode()),
        )?;
        self.complete_mutation(n)?;
        Ok(true)
    }

    /// Re-attest a quarantined key after a rollback (admin path, audited, epoch bump): an operator who
    /// has checked the key against an independent record of revocations declares it good again. Never
    /// resurrects a revoked key.
    ///
    /// # Errors
    /// `InvalidInput` without a named admin; `NotFound` for an unknown key; `PermissionDenied` for a
    /// revoked one.
    pub fn reattest_key(
        &mut self,
        admin: &AdminAction,
        tenant: &str,
        id: &str,
    ) -> std::io::Result<()> {
        admin.validate()?;
        self.guard_security_write()?;
        let not_found = || std::io::Error::new(std::io::ErrorKind::NotFound, "no such key");
        let hash = self
            .keys
            .get(&format!("id:{tenant}:{id}"))
            .map(str::to_string)
            .ok_or_else(not_found)?;
        let meta = self
            .keys
            .get(&format!("h:{hash}"))
            .and_then(KeyMeta::decode)
            .ok_or_else(not_found)?;
        if meta.revoked {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "a revoked key cannot be re-attested",
            ));
        }
        let n = self.security_event(
            "key_reattested",
            &format!("tenant={tenant} id={id} {}", admin.detail()),
        )?;
        self.keys
            .set(&format!("gen:{hash}"), &self.st.gen.to_string())?;
        self.complete_mutation(n)
    }

    /// Grant a permission to a key within `tenant` — the `rel` face's write (`key:{id}#perm @ perm`).
    /// A thin wrapper over the general [`rel::write`] engine, not a second implementation.
    pub fn grant(&mut self, tenant: &str, id: &str, perm: &str) -> std::io::Result<()> {
        rel::write(&mut self.rel, tenant, &format!("key:{id}"), "perm", perm)
    }

    /// Check a permission within `tenant` — [`rel::check`]'s transitive reach over the tuple graph
    /// (so a permission granted through a userset reference, e.g. `key:{id}#perm @
    /// role:admin#perm`, resolves too — not just a direct grant).
    #[must_use]
    pub fn check(&self, tenant: &str, id: &str, perm: &str) -> bool {
        rel::check(&self.rel, tenant, &format!("key:{id}"), "perm", perm)
    }

    /// Direct tuple members, without expanding groups or usersets. Callers that
    /// need a single leaf (such as an identity binding) must enforce both conditions.
    pub fn rel_direct_subjects(
        &self,
        tenant: &str,
        object: &str,
        relation: &str,
    ) -> impl Iterator<Item = &str> {
        self.rel
            .get(&rel::tuple_key(tenant, object, relation))
            .into_iter()
            .flat_map(|v| v.split(' '))
    }

    fn rel_has_direct(&self, tenant: &str, object: &str, relation: &str, subject: &str) -> bool {
        self.rel_direct_subjects(tenant, object, relation)
            .any(|m| m == subject)
    }

    fn is_monotone(&self, object: &str, relation: &str) -> bool {
        rel::is_monotone(object, relation, &self.st.monotone)
    }

    /// Write a relation tuple `object#relation @ subject`, within `tenant` — the general `rel`
    /// face, for any resource type. [`Self::grant`]/[`Self::grant_read`]/group-membership above
    /// are all thin, resource-shaped wrappers over this same engine (`key:{id}`, `secret:{path}`,
    /// `group:{g}` respectively); reach for this one directly for a resource type that doesn't
    /// have its own narrow wrapper yet (e.g. `deployment:{id}#write @ user:{u}`, matching a
    /// Zanzibar-style schema's `resource#relation@subject` shape one level up from any single
    /// resource kind).
    ///
    /// Writing a *monotone* tuple (a revocation/suspension, see [`StoreOptions::monotone_relations`])
    /// is security-relevant and bumps the epoch.
    ///
    /// # Errors
    /// Any `Kvlog` I/O failure.
    pub fn rel_write(
        &mut self,
        tenant: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> std::io::Result<()> {
        if !self.is_monotone(object, relation) {
            return rel::write(&mut self.rel, tenant, object, relation, subject);
        }
        let new = !self.rel_has_direct(tenant, object, relation, subject);
        if new {
            self.guard_security_write()?;
            let n = self.security_mutation(
                "monotone_tuple_written",
                &format!("tenant={tenant} {object}#{relation} @ {subject}"),
                &Intent::RelAdd {
                    key: rel::tuple_key(tenant, object, relation),
                    subject: subject.to_string(),
                },
            )?;
            return self.complete_mutation(n);
        }
        rel::write(&mut self.rel, tenant, object, relation, subject)
    }

    /// Check a relation within `tenant` — the general `rel` face's [`rel::check`], transitive
    /// through userset references. The general counterpart to [`Self::rel_write`].
    #[must_use]
    pub fn rel_check(&self, tenant: &str, object: &str, relation: &str, subject: &str) -> bool {
        rel::check(&self.rel, tenant, object, relation, subject)
    }

    /// Remove a relation tuple — the general `rel` face's delete, the exact dual of
    /// [`Self::rel_write`] — **except that revocation only moves forward**: `revoked#actor` and every
    /// tuple whose relation or object type is in the monotone set (default `revoked`, `suspended`)
    /// are refused with `PermissionDenied` ([`MonotoneViolation`]). Removing any other tuple reduces
    /// authority and therefore bumps the epoch.
    ///
    /// # Errors
    /// `PermissionDenied` for a monotone tuple; any `Kvlog` I/O failure.
    pub fn rel_delete(
        &mut self,
        tenant: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> std::io::Result<()> {
        if self.is_monotone(object, relation) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                MonotoneViolation {
                    object: object.to_string(),
                    relation: relation.to_string(),
                },
            ));
        }
        if !self.rel_has_direct(tenant, object, relation, subject) {
            return Ok(());
        }
        self.guard_security_write()?;
        let n = self.security_mutation(
            "tuple_deleted",
            &format!("tenant={tenant} {object}#{relation} @ {subject}"),
            &Intent::RelRemove {
                key: rel::tuple_key(tenant, object, relation),
                subject: subject.to_string(),
            },
        )?;
        self.complete_mutation(n)
    }

    /// Delete ANY tuple, monotone or not — the explicitly named admin path. Requires a named actor
    /// and a reason; the override is written to the audit chain (and the epoch bumped, and the head
    /// published) BEFORE the tuple is touched, so an unaudited override cannot happen.
    ///
    /// # Errors
    /// `InvalidInput` without actor/reason; any `Kvlog` I/O failure.
    pub fn rel_delete_unchecked(
        &mut self,
        admin: &AdminAction,
        tenant: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> std::io::Result<()> {
        admin.validate()?;
        self.guard_security_write()?;
        let n = self.security_mutation(
            "rel_delete_unchecked",
            &format!(
                "tenant={tenant} {object}#{relation} @ {subject} {}",
                admin.detail()
            ),
            &Intent::RelRemove {
                key: rel::tuple_key(tenant, object, relation),
                subject: subject.to_string(),
            },
        )?;
        self.complete_mutation(n)
    }

    /// Ratelimit: the B/U accumulator over `{id}:{window}`. Returns `true` (allowed) and increments
    /// when the window's count is below `limit`; `false` once the limit is reached. The window is the
    /// time coordinate — a new window starts a fresh count, never re-scanning history. A thin wrapper
    /// over [`fold::ratelimit`] (the free-function form of the same primitive, for callers that keep
    /// their own `Kvlog` collections instead of a full `CredentialStore`).
    pub fn ratelimit(&mut self, id: &str, window: u64, limit: u32) -> std::io::Result<bool> {
        fold::ratelimit(&mut self.rl, id, window, limit)
    }

    /// The count already consumed in `id`'s `window` (what [`Self::ratelimit`] has admitted).
    #[must_use]
    pub fn ratelimit_used(&self, id: &str, window: u64) -> u32 {
        self.rl
            .get(&format!("{id}:{window}"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0)
    }

    // ── the secrets face (OpenBao) — the same engine + the seal ──────────────────────────────────

    /// Unseal the store with the master Seed — required before any secret read/write. Without it the
    /// sealed values on disk are opaque (the Vault "sealed" state). unseal = providing the Seed.
    pub fn unseal(&mut self, seed: &[u8]) {
        self.seal = Some(Seal::from_seed(seed));
    }

    /// Whether the store is sealed (no master Seed this session).
    pub fn is_sealed(&self) -> bool {
        self.seal.is_none()
    }

    /// Put a secret at `path` within `tenant`, optionally leased to expire `ttl_secs` after `now`.
    /// Sealed at rest; returns `false` if the store is still sealed. The tenant is folded into the
    /// seal's key-derivation context (`{tenant}:{path}`, not the bare `path`), not just the storage
    /// key — so a ciphertext can't be silently moved between tenants even by editing the raw
    /// `.kvlog` file directly; the key itself differs.
    pub fn put_secret(
        &mut self,
        tenant: &str,
        path: &str,
        value: &[u8],
        ttl_secs: Option<u64>,
        now: u64,
    ) -> std::io::Result<bool> {
        let Some(seal) = &self.seal else {
            return Ok(false);
        };
        let mut nonce = [0u8; 16];
        nonce.copy_from_slice(&urandom_bytes(16)?);
        let ctx = format!("{tenant}:{path}");
        let sealed = seal.seal(&ctx, value, &nonce);
        self.sec.set(&format!("secret:{ctx}"), &sealed)?;
        if let Some(ttl) = ttl_secs {
            self.lease
                .set(&format!("lease:{ctx}"), &(now + ttl).to_string())?;
        }
        Ok(true)
    }

    /// Get a secret at `path` within `tenant` — checks the lease (expired → None), reads + opens
    /// (wrong seed/tamper → None). Also `None` if the store is sealed or the path is unknown.
    #[must_use]
    pub fn get_secret(&self, tenant: &str, path: &str, now: u64) -> Option<Vec<u8>> {
        let seal = self.seal.as_ref()?;
        let ctx = format!("{tenant}:{path}");
        if let Some(exp) = self
            .lease
            .get(&format!("lease:{ctx}"))
            .and_then(|s| s.parse::<u64>().ok())
        {
            if now >= exp {
                return None;
            }
        }
        seal.open(&ctx, self.sec.get(&format!("secret:{ctx}"))?)
    }

    /// Grant a subject read access to a secret path within `tenant` — the rel face's write
    /// (`secret:{path}#read @ subject`).
    pub fn grant_read(&mut self, tenant: &str, path: &str, subject: &str) -> std::io::Result<()> {
        rel::write(
            &mut self.rel,
            tenant,
            &format!("secret:{path}"),
            "read",
            subject,
        )
    }

    /// Whether `subject` may read the secret at `path` within `tenant` — transitive (a subject
    /// granted through a userset reference, e.g. `role:auditor#read`, resolves too).
    #[must_use]
    pub fn can_read(&self, tenant: &str, path: &str, subject: &str) -> bool {
        rel::check(
            &self.rel,
            tenant,
            &format!("secret:{path}"),
            "read",
            subject,
        )
    }

    /// List secret paths within `tenant` whose path starts with `prefix` (`""` = every path) — a
    /// real scan of `sec`'s own keys via `Kvlog::keys()`, not a maintained side-index (the store
    /// is small enough per tenant that this is the streaming law's own coordinate read, not the
    /// cold re-scan it forbids — one pass over ALREADY-IN-MEMORY keys, not a re-read from disk).
    /// Values are the bare path suffixes (the `secret:{tenant}:` coordinate stripped back off),
    /// matching what `put_secret`/`get_secret`/`delete_secret` themselves take as `path`.
    #[must_use]
    pub fn list_secrets(&self, tenant: &str, prefix: &str) -> Vec<String> {
        let coordinate = format!("secret:{tenant}:");
        let full_prefix = format!("{coordinate}{prefix}");
        self.sec
            .keys()
            .filter(|k| k.starts_with(&full_prefix))
            .map(|k| k[coordinate.len()..].to_string())
            .collect()
    }

    /// Delete every secret (+ its lease) within `tenant` whose path starts with `prefix` (`""` =
    /// every path in the tenant). Returns how many were removed. Built on `list_secrets` +
    /// `delete_secret` — no new storage shape, just the two existing primitives composed.
    pub fn clear_secrets(&mut self, tenant: &str, prefix: &str) -> std::io::Result<usize> {
        let paths = self.list_secrets(tenant, prefix);
        let n = paths.len();
        for path in paths {
            self.delete_secret(tenant, &path)?;
        }
        Ok(n)
    }

    /// Delete a secret and its lease within `tenant`.
    pub fn delete_secret(&mut self, tenant: &str, path: &str) -> std::io::Result<()> {
        let ctx = format!("{tenant}:{path}");
        self.sec.del(&format!("secret:{ctx}"))?;
        self.lease.del(&format!("lease:{ctx}"))
    }

    // ── the identity face (FreeIPA/Keycloak/Kanidm/Logto/aim) — pure HashTrinity GETs, no loops ───
    // accounts = the Map face (acct:{user}:{field}); groups = the NB Set face (membership = a key's
    // presence, the address IS the value); sessions = the Map face. The credential is one single-pass
    // hash (the bulk collapses computational hardness anyway — no slow iterated loop) + a GET + `==`.

    /// The credential value: one `sha256(salt:password)` — single pass, O(1), no loop.
    fn cred_hash(salt: &str, password: &str) -> String {
        sha256::sha256_hex(format!("{salt}:{password}").as_bytes())
    }

    /// The account's lifecycle state as the verifiers see it (deleted beats disabled beats
    /// quarantined; a tombstone is checked first so a half-finished deletion already denies).
    #[must_use]
    pub fn account_state(&self, tenant: &str, username: &str) -> AccountState {
        if self
            .accounts
            .get(&format!("gone:{tenant}:{username}"))
            .is_some()
        {
            return AccountState::Deleted;
        }
        if self
            .accounts
            .get(&format!("acct:{tenant}:{username}:hash"))
            .is_none()
        {
            return AccountState::Missing;
        }
        if self
            .accounts
            .get(&format!("acct:{tenant}:{username}:disabled"))
            .is_some()
        {
            return AccountState::Disabled;
        }
        let gen: u64 = self
            .accounts
            .get(&format!("acct:{tenant}:{username}:gen"))
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if gen < self.st.gen {
            AccountState::Quarantined
        } else {
            AccountState::Active
        }
    }

    /// Register an account within `tenant`. Returns `false` if it already exists (a GET). The tenant
    /// and username must be non-empty and contain no `:` (the same rule delete/disable apply).
    /// Each
    /// field a keyed set; `username` need only be unique within its own tenant. Re-creating a deleted
    /// account clears its tombstone (but none of its old keys/sessions — the delete removed them).
    pub fn create_account(
        &mut self,
        tenant: &str,
        username: &str,
        password: &str,
        email: &str,
        name: &str,
    ) -> std::io::Result<bool> {
        check_ident(tenant, username)?;
        if self
            .accounts
            .get(&format!("acct:{tenant}:{username}:hash"))
            .is_some()
        {
            return Ok(false);
        }
        if self
            .accounts
            .get(&format!("gone:{tenant}:{username}"))
            .is_some_and(|v| v.starts_with("pending"))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "a deletion of this account is still in progress",
            ));
        }
        let salt = urandom_hex(16)?;
        let (ksalt, khash, kemail, kname, kgen, kgone) = (
            format!("acct:{tenant}:{username}:salt"),
            format!("acct:{tenant}:{username}:hash"),
            format!("acct:{tenant}:{username}:email"),
            format!("acct:{tenant}:{username}:name"),
            format!("acct:{tenant}:{username}:gen"),
            format!("gone:{tenant}:{username}"),
        );
        let (hash, gen_s) = (Self::cred_hash(&salt, password), self.st.gen.to_string());
        let mut ops = vec![
            Op::Set(&ksalt, &salt),
            Op::Set(&kemail, email),
            Op::Set(&kname, name),
        ];
        if self.st.gen > 0 {
            ops.push(Op::Set(&kgen, &gen_s));
        }
        if self.accounts.get(&kgone).is_some() {
            ops.push(Op::Del(&kgone));
        }
        // `hash` last: it is the existence marker, so a torn batch never yields a half-made account.
        ops.push(Op::Set(&khash, &hash));
        self.accounts.apply(&ops)?;
        #[cfg(feature = "columnar")]
        block_on(self.idx.create(Account {
            tenant: tenant.to_string(),
            username: username.to_string(),
            email: email.to_string(),
            name: name.to_string(),
        }));
        Ok(true)
    }

    /// Authenticate within `tenant` — the identity GET: read the salt + stored hash, hash the
    /// presented password once, compare (constant time). `Some(account)` iff it matches AND the
    /// account is active (not disabled, deleted or quarantined). O(1), no loop.
    #[must_use]
    pub fn authenticate(&self, tenant: &str, username: &str, password: &str) -> Option<Account> {
        if self.account_state(tenant, username) != AccountState::Active {
            return None;
        }
        let salt = self
            .accounts
            .get(&format!("acct:{tenant}:{username}:salt"))?;
        let stored = self
            .accounts
            .get(&format!("acct:{tenant}:{username}:hash"))?;
        if ct_eq(
            Self::cred_hash(salt, password).as_bytes(),
            stored.as_bytes(),
        ) {
            self.account(tenant, username)
        } else {
            None
        }
    }

    /// Read an account's fields by tenant + username (a GET, no credential) — for token claims
    /// after the code has already authenticated. `None` if no such account.
    #[must_use]
    pub fn account(&self, tenant: &str, username: &str) -> Option<Account> {
        self.accounts
            .get(&format!("acct:{tenant}:{username}:hash"))?;
        Some(Account {
            tenant: tenant.to_string(),
            username: username.to_string(),
            email: self
                .accounts
                .get(&format!("acct:{tenant}:{username}:email"))
                .unwrap_or("")
                .to_string(),
            name: self
                .accounts
                .get(&format!("acct:{tenant}:{username}:name"))
                .unwrap_or("")
                .to_string(),
        })
    }

    /// Every username within `tenant` — the Web visibility read over the accounts table (the keys
    /// at the `:hash` coordinate), not a search. For the management API's "list users".
    #[must_use]
    pub fn list_accounts(&self, tenant: &str) -> Vec<String> {
        let prefix = format!("acct:{tenant}:");
        self.accounts
            .keys()
            .filter_map(|k| {
                k.strip_prefix(&prefix)
                    .and_then(|r| r.strip_suffix(":hash"))
                    .map(str::to_string)
            })
            .collect()
    }

    /// Delete an account **and everything that hangs off it**: its field keys, every API key whose
    /// `owner_sub` is the account (and those keys' permission tuples), every session, access token
    /// (`atok:`) and authorization code of the account, and every non-monotone relation tuple whose
    /// subject (`user:{username}`) or object is the account — group memberships included. Monotone
    /// tuples (revocations/suspensions) are deliberately left: deleting an account must never
    /// un-revoke anything.
    ///
    /// Crash-safe: the epoch event is journaled first, then a `gone:` tombstone (so the account is
    /// already denied by [`Self::verify`]/[`Self::verify_session`]/[`Self::authenticate`]), then an
    /// idempotent cascade (permission tuples before the key records that name them). An interrupted
    /// deletion is completed at the next open.
    ///
    /// # Errors
    /// `InvalidInput` for a tenant/username that is empty or contains `:` (the cascade scans by
    /// prefix; see [`Self::delete_account_legacy`] for accounts created before that rule); any I/O
    /// failure.
    pub fn delete_account(&mut self, tenant: &str, username: &str) -> std::io::Result<()> {
        check_ident(tenant, username)?;
        self.delete_account_inner(tenant, username, "")
    }

    /// [`Self::delete_account`] for an account whose identifiers violate the current rules (empty, or
    /// containing `:` — such accounts could be created before `create_account` validated them). Needs
    /// a named admin, is audited, and the account must exist. Deviation: when `tenant` contains `:`,
    /// tuples are NOT cascaded (their `{tenant}:` prefix could alias another tenant's keys) — the
    /// audit event says so and the operator removes memberships explicitly.
    ///
    /// # Errors
    /// `InvalidInput` without a named admin, `NotFound` if there is no such account; any I/O failure.
    pub fn delete_account_legacy(
        &mut self,
        admin: &AdminAction,
        tenant: &str,
        username: &str,
    ) -> std::io::Result<()> {
        admin.validate()?;
        if matches!(
            self.account_state(tenant, username),
            AccountState::Missing | AccountState::Deleted
        ) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no such account",
            ));
        }
        let note = format!(
            "legacy-identifier {}{}",
            admin.detail(),
            if tenant.contains(':') {
                " tuples-not-cascaded"
            } else {
                ""
            }
        );
        self.delete_account_inner(tenant, username, &note)
    }

    fn delete_account_inner(
        &mut self,
        tenant: &str,
        username: &str,
        note: &str,
    ) -> std::io::Result<()> {
        self.guard_security_write()?;
        let gone = format!("gone:{tenant}:{username}");
        // The tombstone carries the exact identity (hex), because `tenant:user` cannot be split back
        // reliably for legacy identifiers. It is the journaled intent: written with the event's replay
        // record, and `open` resumes the cascade behind it.
        let n = self.security_mutation(
            "account_deleted",
            &format!("tenant={tenant} user={username} {note}"),
            &Intent::set(
                LogId::Accounts,
                gone.clone(),
                format!("pending:{}:{}", hex_of(tenant), hex_of(username)),
            ),
        )?;
        self.cascade_account(tenant, username)?;
        self.accounts.set(&gone, "done")?;
        self.complete_mutation(n)
    }

    /// Complete any deletion a crash interrupted (tombstone still `pending`). Its epoch event was
    /// journaled before the tombstone, so none is written here.
    pub(crate) fn resume_pending_deletions(&mut self) -> std::io::Result<()> {
        let pending: Vec<(String, String, String)> = self
            .accounts
            .iter()
            .filter_map(|(k, v)| {
                let key = k.strip_prefix("gone:")?;
                if v == "pending" {
                    // pre-hex tombstone: best effort split
                    let (t, u) = key.rsplit_once(':')?;
                    return Some((k.clone(), t.to_string(), u.to_string()));
                }
                let mut f = v.strip_prefix("pending:")?.split(':');
                Some((k.clone(), unhex(f.next()?)?, unhex(f.next()?)?))
            })
            .collect();
        for (gone, tenant, username) in pending {
            self.cascade_account(&tenant, &username)?;
            self.accounts.set(&gone, "done")?;
        }
        Ok(())
    }

    /// The idempotent body of [`Self::delete_account`]. Ordering matters for crash safety: everything
    /// that is *found through* a record is removed before that record (permission tuples before the
    /// `id:` key mapping that names them), so an interrupted run can always rediscover its work.
    fn cascade_account(&mut self, tenant: &str, username: &str) -> std::io::Result<()> {
        // 1. sessions, access tokens, one-time codes
        self.purge_sessions_of(tenant, username)?;

        // 2. API keys owned by the account (+ their permission tuples). Exact tenant match from the
        //    decoded record, not just the `id:{tenant}:` prefix.
        let id_prefix = format!("id:{tenant}:");
        let owned: Vec<(String, String)> = self
            .keys
            .iter()
            .filter(|(k, _)| k.starts_with(&id_prefix))
            .filter_map(|(k, hash)| {
                let meta = KeyMeta::decode(self.keys.get(&format!("h:{hash}"))?)?;
                (meta.owner_sub == username && meta.tenant == tenant)
                    .then(|| (k.clone(), hash.clone()))
            })
            .collect();
        if !owned.is_empty() {
            let mut key_ops: Vec<String> = Vec::new();
            let mut rel_ops: Vec<String> = Vec::new();
            for (idkey, hash) in &owned {
                key_ops.push(format!("h:{hash}"));
                key_ops.push(format!("gen:{hash}"));
                key_ops.push(idkey.clone());
                let id = idkey.strip_prefix(&id_prefix).unwrap_or(idkey);
                rel_ops.push(rel::tuple_key(tenant, &format!("key:{id}"), "perm"));
            }
            // tuples first: the `id:` records are how a resumed run finds them again
            let ops: Vec<Op<'_>> = rel_ops.iter().map(|k| Op::Del(k)).collect();
            self.rel.apply(&ops)?;
            let ops: Vec<Op<'_>> = key_ops.iter().map(|k| Op::Del(k)).collect();
            self.keys.apply(&ops)?;
        }

        // 3. relation tuples: the account as subject (memberships, grants) or as object. Skipped for
        //    a tenant containing ':' (its prefix is ambiguous; legacy path only).
        if !tenant.contains(':') {
            let subject = format!("user:{username}");
            let prefix = format!("{tenant}:");
            let mut rewrites: Vec<(String, Option<String>)> = Vec::new();
            for (k, v) in self.rel.iter() {
                let Some(rest) = k.strip_prefix(&prefix) else {
                    continue;
                };
                let Some((object, relation)) = rest.rsplit_once('#') else {
                    continue;
                };
                if self.is_monotone(object, relation) {
                    continue;
                }
                if object == subject {
                    rewrites.push((k.clone(), None));
                } else if v.split(' ').any(|m| m == subject) {
                    let remaining: Vec<&str> = v
                        .split(' ')
                        .filter(|m| !m.is_empty() && *m != subject)
                        .collect();
                    rewrites.push((
                        k.clone(),
                        (!remaining.is_empty()).then(|| remaining.join(" ")),
                    ));
                }
            }
            if !rewrites.is_empty() {
                let ops: Vec<Op<'_>> = rewrites
                    .iter()
                    .map(|(k, v)| match v {
                        Some(v) => Op::Set(k, v),
                        None => Op::Del(k),
                    })
                    .collect();
                self.rel.apply(&ops)?;
            }
        }

        // 4. the account's own fields
        let fields: Vec<String> = ["hash", "salt", "email", "name", "disabled", "gen"]
            .iter()
            .map(|f| format!("acct:{tenant}:{username}:{f}"))
            .filter(|k| self.accounts.get(k).is_some())
            .collect();
        let ops: Vec<Op<'_>> = fields.iter().map(|k| Op::Del(k)).collect();
        self.accounts.apply(&ops)?;
        #[cfg(feature = "columnar")]
        block_on(self.idx.delete::<Account>(&format!("{tenant}:{username}")));
        Ok(())
    }

    /// Delete every session, access token and one-time code belonging to `(tenant, username)`.
    fn purge_sessions_of(&mut self, tenant: &str, username: &str) -> std::io::Result<()> {
        let owned = |v: &str| {
            let mut f = v.splitn(3, '|');
            f.next() == Some(tenant) && f.next() == Some(username)
        };
        let mut doomed: Vec<String> = Vec::new();
        for (k, v) in self.sessions.iter() {
            if let Some(h) = k
                .strip_prefix("sess:")
                .and_then(|r| r.strip_suffix(":user"))
            {
                if v == username && self.sessions.get(&format!("sess:{h}:tenant")) == Some(tenant) {
                    doomed.extend(
                        ["tenant", "user", "exp"]
                            .iter()
                            .map(|f| format!("sess:{h}:{f}")),
                    );
                }
            } else if (k.starts_with("atok:") || k.starts_with("code:")) && owned(v) {
                doomed.push(k.clone());
            }
        }
        let ops: Vec<Op<'_>> = doomed.iter().map(|k| Op::Del(k)).collect();
        self.sessions.apply(&ops)
    }

    /// Disable an account: it can no longer authenticate, and every key it owns, session, token and
    /// code stops verifying (existing sessions/tokens/codes are deleted so they cannot revive if the
    /// account is ever re-enabled). Returns `false` if there is no such account. Bumps the epoch.
    ///
    /// Disabling only moves forward: re-enabling needs [`Self::enable_account_unchecked`].
    pub fn disable_account(&mut self, tenant: &str, username: &str) -> std::io::Result<bool> {
        check_ident(tenant, username)?;
        self.disable_account_inner(tenant, username, "")
    }

    /// [`Self::disable_account`] for an account with identifiers the current rules reject (see
    /// [`Self::delete_account_legacy`]). Needs a named admin; audited.
    ///
    /// # Errors
    /// `InvalidInput` without a named admin; any I/O failure.
    pub fn disable_account_legacy(
        &mut self,
        admin: &AdminAction,
        tenant: &str,
        username: &str,
    ) -> std::io::Result<bool> {
        admin.validate()?;
        self.disable_account_inner(
            tenant,
            username,
            &format!("legacy-identifier {}", admin.detail()),
        )
    }

    fn disable_account_inner(
        &mut self,
        tenant: &str,
        username: &str,
        note: &str,
    ) -> std::io::Result<bool> {
        if matches!(
            self.account_state(tenant, username),
            AccountState::Missing | AccountState::Deleted
        ) {
            return Ok(false);
        }
        // The marker alone is NOT evidence that the disable finished: a crash or I/O error between
        // writing it and the end of the purge leaves the account's credentials on disk. So a retry
        // finishes whatever is left (idempotent; a no-op when the purge already completed).
        if self
            .accounts
            .get(&format!("acct:{tenant}:{username}:disabled"))
            .is_some()
        {
            self.finish_disable_purge(tenant, username)?;
            return Ok(true);
        }
        self.guard_security_write()?;
        // The marker is the journaled intent (written with the event's replay record): while its
        // value is `purge:…` the disable is incomplete and `open` resumes it; `1` means the purge ran
        // to completion. The exact identity is carried hex-encoded, like a deletion tombstone, so a
        // legacy identifier cannot be mis-split on resume.
        let n = self.security_mutation(
            "account_disabled",
            &format!("tenant={tenant} user={username} {note}"),
            &Intent::set(
                LogId::Accounts,
                format!("acct:{tenant}:{username}:disabled"),
                format!(
                    "{DISABLE_PURGE_PENDING}{}:{}",
                    hex_of(tenant),
                    hex_of(username)
                ),
            ),
        )?;
        self.finish_disable_purge(tenant, username)?;
        self.complete_mutation(n)?;
        Ok(true)
    }

    /// Delete the account's sessions, access tokens and codes, THEN record that the disable is
    /// complete (`1`). Idempotent; only ever deletes.
    fn finish_disable_purge(&mut self, tenant: &str, username: &str) -> std::io::Result<()> {
        self.purge_sessions_of(tenant, username)?;
        let marker = format!("acct:{tenant}:{username}:disabled");
        if self.accounts.get(&marker) != Some("1") {
            self.accounts.set(&marker, "1")?;
        }
        Ok(())
    }

    /// Complete any disable a crash interrupted (marker still `purge:…`). Its epoch event was
    /// journaled before the marker, so none is written here. Run at every open.
    pub(crate) fn resume_pending_disables(&mut self) -> std::io::Result<()> {
        let pending: Vec<(String, String)> = self
            .accounts
            .iter()
            .filter(|(k, _)| k.starts_with("acct:") && k.ends_with(":disabled"))
            .filter_map(|(_, v)| {
                let mut f = v.strip_prefix(DISABLE_PURGE_PENDING)?.split(':');
                Some((unhex(f.next()?)?, unhex(f.next()?)?))
            })
            .collect();
        for (tenant, username) in pending {
            self.finish_disable_purge(&tenant, &username)?;
        }
        Ok(())
    }

    /// Re-enable a disabled account (admin path, audited, epoch bump). The account's old sessions
    /// are already gone; it must authenticate afresh. Accepts legacy identifiers (it is admin-only).
    ///
    /// # Errors
    /// `InvalidInput` without a named admin; any I/O failure.
    pub fn enable_account_unchecked(
        &mut self,
        admin: &AdminAction,
        tenant: &str,
        username: &str,
    ) -> std::io::Result<()> {
        admin.validate()?;
        self.guard_security_write()?;
        // Never lift the marker over leftover credentials: finish (or redo — it is idempotent and
        // only deletes) the purge first, so an interrupted or legacy-written disable, or a token
        // minted while the account was disabled, cannot revive. If this fails the account stays
        // disabled.
        self.purge_sessions_of(tenant, username)?;
        let n = self.security_event(
            "account_enabled",
            &format!("tenant={tenant} user={username} {}", admin.detail()),
        )?;
        self.accounts
            .del(&format!("acct:{tenant}:{username}:disabled"))?;
        self.complete_mutation(n)
    }

    /// Re-attest an account quarantined by an acknowledged rollback (admin path, audited). Does not
    /// resurrect a deleted account or re-enable a disabled one. Accepts legacy identifiers.
    ///
    /// # Errors
    /// `InvalidInput` without a named admin; `NotFound` if there is no such account.
    pub fn reattest_account(
        &mut self,
        admin: &AdminAction,
        tenant: &str,
        username: &str,
    ) -> std::io::Result<()> {
        admin.validate()?;
        self.guard_security_write()?;
        if matches!(
            self.account_state(tenant, username),
            AccountState::Missing | AccountState::Deleted
        ) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "no such account",
            ));
        }
        let n = self.security_event(
            "account_reattested",
            &format!("tenant={tenant} user={username} {}", admin.detail()),
        )?;
        self.accounts.set(
            &format!("acct:{tenant}:{username}:gen"),
            &self.st.gen.to_string(),
        )?;
        self.complete_mutation(n)
    }

    /// Raw `{tenant}:{username}` coordinates of accounts whose identifiers the current rules would
    /// reject (more than one `:` between the markers, or an empty part) — accounts created before
    /// `create_account` validated identifiers. Each can be handled with the `*_legacy` admin methods.
    #[must_use]
    pub fn nonconforming_accounts(&self) -> Vec<String> {
        self.accounts
            .keys()
            .filter_map(|k| k.strip_prefix("acct:")?.strip_suffix(":hash"))
            .filter(|mid| {
                let parts: Vec<&str> = mid.split(':').collect();
                parts.len() != 2 || parts.iter().any(|p| p.is_empty())
            })
            .map(str::to_string)
            .collect()
    }

    // ── the columnar face (iotadb) — real typed SELECT/FOLD, alongside kv's point GETs ───────────

    /// Every account within `tenant` — the columnar SELECT face (`iotadb::Db::filter`), a typed
    /// scan returning full [`Account`] records where [`Self::list_accounts`] only returns bare
    /// usernames.
    #[cfg(feature = "columnar")]
    #[must_use]
    pub fn accounts_by_tenant(&self, tenant: &str) -> Vec<Account> {
        block_on(self.idx.filter::<Account>(|a| a.tenant == tenant))
    }

    /// Account count per tenant, across every tenant — the columnar FOLD face
    /// (`iotadb::Db::group_sum`), the keyed accumulator over the whole table. Not the same "fold"
    /// as [`Self::ratelimit`]'s window accumulator (a different B/U instance, over a different
    /// coordinate) — this is iotadb's STORE/SELECT/**FOLD** trinity, GROUP BY tenant, COUNT(*).
    #[cfg(feature = "columnar")]
    #[must_use]
    pub fn account_counts_by_tenant(&self) -> Vec<(String, i64)> {
        block_on(
            self.idx
                .group_sum::<Account, String>(|a| a.tenant.clone(), |_| 1),
        )
    }

    /// Add `username` to `group` within `tenant` — the rel tuple `group:{group}#member @
    /// user:{username}`. A group may itself be a member of another group (write the member as
    /// `group:{other}#member`) — [`in_group`]'s transitive reach resolves nested groups for free,
    /// not a separate feature.
    pub fn add_member(&mut self, tenant: &str, group: &str, username: &str) -> std::io::Result<()> {
        self.rel_write(
            tenant,
            &format!("group:{group}"),
            "member",
            &format!("user:{username}"),
        )
    }

    /// Is `username` in `group` within `tenant`, directly or via nested group membership?
    #[must_use]
    pub fn in_group(&self, tenant: &str, group: &str, username: &str) -> bool {
        rel::check(
            &self.rel,
            tenant,
            &format!("group:{group}"),
            "member",
            &format!("user:{username}"),
        )
    }

    /// Remove `username` from `group` within `tenant` (direct membership only — removing a nested
    /// group's membership is done at the nested group itself). Reduces authority, so it bumps the
    /// epoch.
    pub fn remove_member(
        &mut self,
        tenant: &str,
        group: &str,
        username: &str,
    ) -> std::io::Result<()> {
        self.rel_delete(
            tenant,
            &format!("group:{group}"),
            "member",
            &format!("user:{username}"),
        )
    }

    // ── actor revocation — RFC 8693 delegation chains, over the same rel engine ───────────────────
    //
    // Revocation is a monotone rel-tuple write (`revoked#actor @ {principal_id}`, tenant-scoped,
    // the same set face every other revocation in this crate uses). A delegation chain is just the
    // list of its actors' subject ids, so the token's wire types stay with the token issuer.

    /// Revoke a principal (a delegation-chain actor id) within `tenant`. Idempotent; there is no
    /// un-revoke. Written through [`Self::rel_write`], so it bumps the epoch.
    pub fn revoke_actor(&mut self, tenant: &str, principal_id: &str) -> std::io::Result<()> {
        self.rel_write(tenant, "revoked", "actor", principal_id)
    }

    /// Whether a principal has been revoked within `tenant`.
    #[must_use]
    pub fn is_actor_revoked(&self, tenant: &str, principal_id: &str) -> bool {
        rel::check(&self.rel, tenant, "revoked", "actor", principal_id)
    }

    /// Whether every actor of a delegation chain (current and delegated-from alike: a chain is a
    /// trust delegation, so one cut link breaks it) is still unrevoked within `tenant`. Call before
    /// trusting a decoded token's `act` chain; pass its subject ids.
    #[must_use]
    pub fn chain_is_valid<'a>(
        &self,
        tenant: &str,
        actors: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        actors
            .into_iter()
            .all(|actor| !self.is_actor_revoked(tenant, actor))
    }

    /// Open a session for `username`, expiring `ttl_secs` after `now`. Returns the opaque token.
    ///
    /// # Errors
    /// `PermissionDenied` unless the account exists and is active; any I/O failure.
    pub fn open_session(
        &mut self,
        tenant: &str,
        username: &str,
        ttl_secs: u64,
        now: u64,
    ) -> std::io::Result<String> {
        if self.account_state(tenant, username) != AccountState::Active {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "no active account to open a session for",
            ));
        }
        let token = format!("se_{}", &urandom_hex(20)?[..32]);
        let h = sha256::sha256_hex(token.as_bytes());
        let (kt, ku, ke) = (
            format!("sess:{h}:tenant"),
            format!("sess:{h}:user"),
            format!("sess:{h}:exp"),
        );
        let exp = (now + ttl_secs).to_string();
        self.sessions.apply(&[
            Op::Set(&kt, tenant),
            Op::Set(&ke, &exp),
            Op::Set(&ku, username),
        ])?;
        Ok(token)
    }

    /// Verify a session token at `now` — GETs + comparisons. `Some((tenant, user))` iff live AND the
    /// owning account still exists and is active (not disabled, deleted or quarantined). O(1).
    #[must_use]
    pub fn verify_session(&self, token: &str, now: u64) -> Option<(String, String)> {
        self.verify_session_stamped(token, now)
            .map(|s| (s.tenant, s.user))
    }

    /// [`Self::verify_session`], stamped with the epoch the verdict was made at.
    #[must_use]
    pub fn verify_session_stamped(&self, token: &str, now: u64) -> Option<SessionInfo> {
        let h = sha256::sha256_hex(token.as_bytes());
        let exp: u64 = self.sessions.get(&format!("sess:{h}:exp"))?.parse().ok()?;
        if now >= exp {
            return None;
        }
        let tenant = self.sessions.get(&format!("sess:{h}:tenant"))?.to_string();
        let user = self.sessions.get(&format!("sess:{h}:user"))?.to_string();
        (self.account_state(&tenant, &user) == AccountState::Active).then_some(SessionInfo {
            tenant,
            user,
            epoch: self.st.epoch,
        })
    }

    /// Close a session (logout). Bumps the epoch (a closed session must stay closed across a restore).
    pub fn close_session(&mut self, token: &str) -> std::io::Result<()> {
        let h = sha256::sha256_hex(token.as_bytes());
        let (kt, ku, ke) = (
            format!("sess:{h}:tenant"),
            format!("sess:{h}:user"),
            format!("sess:{h}:exp"),
        );
        let (Some(tenant), Some(user)) = (
            self.sessions.get(&kt).map(str::to_string),
            self.sessions.get(&ku).map(str::to_string),
        ) else {
            // Nothing (complete) to close; still clear any stray fragment.
            return self
                .sessions
                .apply(&[Op::Del(&kt), Op::Del(&ku), Op::Del(&ke)]);
        };
        self.guard_security_write()?;
        let n = self.security_mutation(
            "session_closed",
            &format!("tenant={tenant} user={user}"),
            &Intent::del(LogId::Sessions, [kt, ku, ke]),
        )?;
        self.complete_mutation(n)
    }

    // ── the OIDC authorization-code flow store (codes + access tokens) — GETs, no loops ──────────

    /// Store a one-time authorization code's grant (`c.tenant` travels with it).
    ///
    /// # Errors
    /// `InvalidInput` if a field contains `|` or a control character (it would shift the record's
    /// fields); any I/O failure.
    pub fn oidc_put_code(&mut self, code: &str, c: &OidcCode, exp: u64) -> std::io::Result<()> {
        for (what, v) in [
            ("code", code),
            ("tenant", &c.tenant),
            ("user", &c.user),
            ("client", &c.client),
            ("redirect", &c.redirect),
            ("nonce", &c.nonce),
            ("challenge", &c.challenge),
        ] {
            check_field(what, v)?;
        }
        self.sessions.set(
            &format!("code:{code}"),
            &format!(
                "{}|{}|{}|{}|{}|{}|{}",
                c.tenant, c.user, c.client, c.redirect, c.nonce, c.challenge, exp
            ),
        )
    }

    /// Redeem an authorization code — a GET then a del (one-time use). `None` if unknown/expired, if
    /// the account is no longer active, or if the code could not be durably consumed (fail closed:
    /// never hand out a code that might still be redeemable).
    #[must_use]
    pub fn oidc_take_code(&mut self, code: &str, now: u64) -> Option<OidcCode> {
        let rec = self.sessions.get(&format!("code:{code}"))?.to_string();
        // Redeeming a one-time code is a security-relevant event: it is journaled (epoch bump +
        // anchor) BEFORE the code is deleted, so restoring a snapshot taken while the code was
        // still redeemable is detected as a rollback. Any failure here fails closed.
        let mut head = rec.splitn(3, '|');
        let (t, u) = (head.next()?, head.next()?);
        self.guard_security_write().ok()?;
        let n = self
            .security_mutation(
                "oidc_code_redeemed",
                &format!("tenant={t} user={u}"),
                &Intent::del(LogId::Sessions, [format!("code:{code}")]),
            )
            .ok()?;
        self.complete_mutation(n).ok()?;
        let mut f = rec.splitn(7, '|');
        let grant = OidcCode {
            tenant: f.next()?.to_string(),
            user: f.next()?.to_string(),
            client: f.next()?.to_string(),
            redirect: f.next()?.to_string(),
            nonce: f.next()?.to_string(),
            challenge: f.next()?.to_string(),
        };
        let exp: u64 = f.next()?.parse().ok()?;
        (now < exp && self.account_state(&grant.tenant, &grant.user) == AccountState::Active)
            .then_some(grant)
    }

    /// Store an access token → `(tenant, user)` (for `/userinfo`).
    pub fn oidc_put_access(
        &mut self,
        token: &str,
        tenant: &str,
        user: &str,
        exp: u64,
    ) -> std::io::Result<()> {
        check_field("tenant", tenant)?;
        check_field("user", user)?;
        let h = sha256::sha256_hex(token.as_bytes());
        self.sessions
            .set(&format!("atok:{h}"), &format!("{tenant}|{user}|{exp}"))
    }

    /// Resolve an access token to its `(tenant, user)` at `now` (a GET). `None` if unknown/expired or
    /// the owning account is no longer active.
    #[must_use]
    pub fn oidc_get_access(&self, token: &str, now: u64) -> Option<(String, String)> {
        let h = sha256::sha256_hex(token.as_bytes());
        let rec = self.sessions.get(&format!("atok:{h}"))?;
        let mut f = rec.splitn(3, '|');
        let tenant = f.next()?.to_string();
        let user = f.next()?.to_string();
        let exp: u64 = f.next()?.parse().ok()?;
        (now < exp && self.account_state(&tenant, &user) == AccountState::Active)
            .then_some((tenant, user))
    }
}

#[cfg(test)]
mod crash_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(name);
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn create_then_verify_roundtrip() {
        let dir = scratch("verify");
        let mut s = CredentialStore::open(&dir).unwrap();
        let nk = s.create("t", "acme", "ci-token", None, 1000).unwrap();
        let meta = s.verify(&nk.key, 1000).expect("valid key verifies");
        assert_eq!(meta.owner, "acme");
        assert_eq!(meta.tenant, "t");
        assert_eq!(meta.id, nk.id);
        // a wrong key never verifies
        assert!(s.verify("tc_deadbeef", 1000).is_none());
        assert!(s.verify(&format!("{}x", nk.key), 1000).is_none());
    }

    #[test]
    fn revoke_invalidates() {
        let dir = scratch("revoke");
        let mut s = CredentialStore::open(&dir).unwrap();
        let nk = s.create("t", "acme", "k", None, 0).unwrap();
        assert!(s.verify(&nk.key, 0).is_some());
        assert!(s.revoke("t", &nk.id).unwrap());
        assert!(
            s.verify(&nk.key, 0).is_none(),
            "revoked key must not verify"
        );
    }

    #[test]
    fn revoke_requires_the_right_tenant() {
        let dir = scratch("revoke_tenant");
        let mut s = CredentialStore::open(&dir).unwrap();
        let nk = s.create("tenant_a", "acme", "k", None, 0).unwrap();
        assert!(
            !s.revoke("tenant_b", &nk.id).unwrap(),
            "wrong tenant can't revoke another tenant's key"
        );
        assert!(s.verify(&nk.key, 0).is_some(), "still valid");
        assert!(s.revoke("tenant_a", &nk.id).unwrap());
        assert!(s.verify(&nk.key, 0).is_none());
    }

    #[test]
    fn key_by_id_finds_a_key_across_tenants_and_after_revoke() {
        let dir = scratch("key_by_id");
        let mut s = CredentialStore::open(&dir).unwrap();
        let a = s.create("tenant_a", "acme", "a", None, 0).unwrap();
        let b = s.create("tenant_b", "acme", "b", None, 0).unwrap();
        assert_eq!(s.key_by_id(&a.id).unwrap().tenant, "tenant_a");
        assert!(s.revoke("tenant_a", &a.id).unwrap());
        let after = s
            .key_by_id(&a.id)
            .expect("a revoked key stays findable for the admin tool");
        assert_eq!(after.tenant, "tenant_a");
        assert!(after.revoked);
        assert_eq!(s.key_by_id(&b.id).unwrap().tenant, "tenant_b");
        assert!(s.key_by_id("0123456789abcdef01234567").is_none());
    }

    #[test]
    fn list_keys_returns_metadata_and_filters_by_owner() {
        let dir = scratch("list_keys");
        let mut s = CredentialStore::open(&dir).unwrap();
        let acme = s
            .create_with_meta(
                "portal",
                "tenant-acme",
                "ci",
                Some(60),
                100,
                CreateKeyMeta {
                    owner_sub: "user-1".to_string(),
                    scopes: vec!["hosting.deployments:read".to_string()],
                    rate_limit: Some(KeyRateLimit {
                        tokens: 100,
                        refill_rate: 10,
                        refill_interval: 60,
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        s.create("portal", "tenant-globex", "ci", None, 101)
            .unwrap();

        let keys = s.list_keys("portal", Some("tenant-acme"));
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].id, acme.id);
        assert_eq!(keys[0].owner_sub, "user-1");
        assert_eq!(keys[0].scopes, vec!["hosting.deployments:read"]);
        assert_eq!(keys[0].expires, Some(160));
        assert_eq!(keys[0].rate_limit.as_ref().unwrap().tokens, 100);

        assert!(s.revoke("portal", &acme.id).unwrap());
        assert!(
            s.list_keys("portal", Some("tenant-acme")).is_empty(),
            "revoked keys stay out of live lists"
        );
    }

    #[test]
    fn expiry_invalidates() {
        let dir = scratch("expiry");
        let mut s = CredentialStore::open(&dir).unwrap();
        let nk = s.create("t", "acme", "k", Some(60), 1000).unwrap();
        assert!(s.verify(&nk.key, 1059).is_some(), "valid before expiry");
        assert!(s.verify(&nk.key, 1060).is_none(), "invalid at/after expiry");
    }

    #[test]
    fn permissions_grant_and_check() {
        let dir = scratch("perms");
        let mut s = CredentialStore::open(&dir).unwrap();
        let nk = s.create("t", "acme", "k", None, 0).unwrap();
        assert!(!s.check("t", &nk.id, "deploy:write"));
        s.grant("t", &nk.id, "deploy:write").unwrap();
        s.grant("t", &nk.id, "deploy:read").unwrap();
        s.grant("t", &nk.id, "deploy:write").unwrap(); // idempotent
        assert!(s.check("t", &nk.id, "deploy:write"));
        assert!(s.check("t", &nk.id, "deploy:read"));
        assert!(!s.check("t", &nk.id, "billing:write"));
    }

    #[test]
    fn general_rel_write_check_delete_work_on_any_resource_type() {
        let dir = scratch("general_rel");
        let mut s = CredentialStore::open(&dir).unwrap();
        // `deployment:{id}#write` -- a resource type with no dedicated wrapper, matching a
        // Zanzibar-style schema's `resource#relation@subject` shape (authz-architecture.md).
        assert!(!s.rel_check("acme", "deployment:dep-1", "write", "user:alice"));
        s.rel_write("acme", "deployment:dep-1", "write", "user:alice")
            .unwrap();
        assert!(s.rel_check("acme", "deployment:dep-1", "write", "user:alice"));
        assert!(!s.rel_check("acme", "deployment:dep-1", "write", "user:bob"));

        // Transitive through a userset reference -- the same mechanism `rel::check` already
        // proves for `key:{id}`/`secret:{path}`, now reachable for a fresh resource type too.
        s.rel_write("acme", "deployment:dep-2", "write", "tenant:acme#write")
            .unwrap();
        s.rel_write("acme", "tenant:acme", "write", "user:carol")
            .unwrap();
        assert!(
            s.rel_check("acme", "deployment:dep-2", "write", "user:carol"),
            "carol reaches deployment:dep-2#write via tenant:acme#write"
        );

        // Delete is the exact dual, and tenants stay isolated.
        s.rel_delete("acme", "deployment:dep-1", "write", "user:alice")
            .unwrap();
        assert!(!s.rel_check("acme", "deployment:dep-1", "write", "user:alice"));
        assert!(!s.rel_check("other-tenant", "deployment:dep-1", "write", "user:alice"));
    }

    #[test]
    fn ratelimit_per_window() {
        let dir = scratch("rl");
        let mut s = CredentialStore::open(&dir).unwrap();
        let nk = s.create("t", "acme", "k", None, 0).unwrap();
        // limit 3 in window 100
        assert!(s.ratelimit(&nk.id, 100, 3).unwrap());
        assert!(s.ratelimit(&nk.id, 100, 3).unwrap());
        assert!(s.ratelimit(&nk.id, 100, 3).unwrap());
        assert!(
            !s.ratelimit(&nk.id, 100, 3).unwrap(),
            "4th in window denied"
        );
        // the next window resets
        assert!(s.ratelimit(&nk.id, 101, 3).unwrap());
    }

    #[test]
    fn survives_restart() {
        let dir = scratch("restart");
        let id;
        let key;
        {
            let mut s = CredentialStore::open(&dir).unwrap();
            let nk = s.create("t", "acme", "k", None, 0).unwrap();
            s.grant("t", &nk.id, "deploy:write").unwrap();
            id = nk.id.clone();
            key = nk.key.clone();
        }
        // reopen from the .kvlog alone
        {
            let mut s2 = CredentialStore::open(&dir).unwrap();
            assert!(s2.verify(&key, 0).is_some(), "key survives restart");
            assert!(s2.check("t", &id, "deploy:write"), "grant survives restart");
            assert!(s2.revoke("t", &id).unwrap());
        }
        // and revocation persists across another restart
        let s3 = CredentialStore::open(&dir).unwrap();
        assert!(s3.verify(&key, 0).is_none(), "revocation persists");
    }

    // ── the secrets face (OpenBao) ───────────────────────────────────────────────────────────────

    #[test]
    fn secret_roundtrip_requires_unseal() {
        let dir = scratch("sec");
        let mut s = CredentialStore::open(&dir).unwrap();
        assert!(s.is_sealed());
        assert!(
            !s.put_secret("t", "db/pw", b"hunter2", None, 0).unwrap(),
            "sealed: write refused"
        );
        s.unseal(b"master-seed");
        assert!(s.put_secret("t", "db/pw", b"hunter2", None, 0).unwrap());
        assert_eq!(s.get_secret("t", "db/pw", 0).unwrap(), b"hunter2");
    }

    #[test]
    fn secret_opaque_at_rest_wrong_seed_fails_right_seed_recovers() {
        let dir = scratch("sec_seed");
        {
            let mut s = CredentialStore::open(&dir).unwrap();
            s.unseal(b"right-seed");
            s.put_secret("t", "api/token", b"s3cr3t", None, 0).unwrap();
            assert_eq!(s.get_secret("t", "api/token", 0).unwrap(), b"s3cr3t");
        }
        // plaintext never hits disk
        let raw = std::fs::read_to_string(dir.join("sec.kvlog")).unwrap();
        assert!(!raw.contains("s3cr3t"));
        // a wrong seed can't open it
        {
            let mut bad = CredentialStore::open(&dir).unwrap();
            bad.unseal(b"wrong-seed");
            assert!(bad.get_secret("t", "api/token", 0).is_none());
        }
        // the right seed recovers it after restart (durable + sealed)
        let mut good = CredentialStore::open(&dir).unwrap();
        good.unseal(b"right-seed");
        assert_eq!(good.get_secret("t", "api/token", 0).unwrap(), b"s3cr3t");
    }

    #[test]
    fn secret_lease_expires() {
        let dir = scratch("sec_lease");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.unseal(b"m");
        s.put_secret("t", "tmp", b"v", Some(30), 100).unwrap();
        assert!(s.get_secret("t", "tmp", 129).is_some());
        assert!(
            s.get_secret("t", "tmp", 130).is_none(),
            "leased secret expires"
        );
    }

    #[test]
    fn secret_read_policy() {
        let dir = scratch("sec_policy");
        let mut s = CredentialStore::open(&dir).unwrap();
        assert!(!s.can_read("t", "prod/db", "user:alice"));
        s.grant_read("t", "prod/db", "user:alice").unwrap();
        assert!(s.can_read("t", "prod/db", "user:alice"));
        assert!(!s.can_read("t", "prod/db", "user:bob"));
    }

    #[test]
    fn secrets_are_tenant_scoped_even_with_one_seal() {
        // Same path, two tenants, one master seed — the ciphertext itself differs (the seal's
        // key-derivation context is tenant-qualified), not just the storage key.
        let dir = scratch("sec_tenant");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.unseal(b"shared-seed");
        s.put_secret("tenant_a", "db/pw", b"secret-a", None, 0)
            .unwrap();
        s.put_secret("tenant_b", "db/pw", b"secret-b", None, 0)
            .unwrap();
        assert_eq!(s.get_secret("tenant_a", "db/pw", 0).unwrap(), b"secret-a");
        assert_eq!(s.get_secret("tenant_b", "db/pw", 0).unwrap(), b"secret-b");
    }

    #[test]
    fn list_secrets_scopes_by_tenant_and_prefix() {
        let dir = scratch("sec_list");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.unseal(b"m");
        s.put_secret("t", "cache/a", b"1", None, 0).unwrap();
        s.put_secret("t", "cache/b", b"2", None, 0).unwrap();
        s.put_secret("t", "db/pw", b"3", None, 0).unwrap();
        s.put_secret("other_tenant", "cache/a", b"4", None, 0)
            .unwrap();

        let mut all = s.list_secrets("t", "");
        all.sort();
        assert_eq!(
            all,
            vec!["cache/a", "cache/b", "db/pw"],
            "every path in this tenant, no others"
        );

        let mut cache_only = s.list_secrets("t", "cache/");
        cache_only.sort();
        assert_eq!(cache_only, vec!["cache/a", "cache/b"], "prefix-scoped");

        assert_eq!(
            s.list_secrets("other_tenant", ""),
            vec!["cache/a"],
            "tenant isolation holds for listing too"
        );
    }

    #[test]
    fn clear_secrets_removes_only_the_matching_prefix_within_one_tenant() {
        let dir = scratch("sec_clear");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.unseal(b"m");
        s.put_secret("t", "cache/a", b"1", None, 0).unwrap();
        s.put_secret("t", "cache/b", b"2", None, 0).unwrap();
        s.put_secret("t", "db/pw", b"3", None, 0).unwrap();
        s.put_secret("other_tenant", "cache/a", b"4", None, 0)
            .unwrap();

        let removed = s.clear_secrets("t", "cache/").unwrap();
        assert_eq!(removed, 2);
        assert!(s.get_secret("t", "cache/a", 0).is_none());
        assert!(s.get_secret("t", "cache/b", 0).is_none());
        assert!(
            s.get_secret("t", "db/pw", 0).is_some(),
            "non-matching prefix untouched"
        );
        assert!(
            s.get_secret("other_tenant", "cache/a", 0).is_some(),
            "other tenant untouched"
        );
    }

    // ── the identity face ────────────────────────────────────────────────────────────────────────

    #[test]
    fn account_create_authenticate() {
        let dir = scratch("acct");
        let mut s = CredentialStore::open(&dir).unwrap();
        assert!(s
            .create_account("t", "alice", "hunter2", "alice@x.io", "Alice")
            .unwrap());
        assert!(
            !s.create_account("t", "alice", "other", "", "").unwrap(),
            "duplicate refused"
        );
        let a = s
            .authenticate("t", "alice", "hunter2")
            .expect("right password");
        assert_eq!(a.email, "alice@x.io");
        assert_eq!(a.name, "Alice");
        assert!(s.authenticate("t", "alice", "wrong").is_none());
        assert!(s.authenticate("t", "nobody", "x").is_none());
    }

    #[test]
    fn same_username_in_different_tenants_are_different_accounts() {
        let dir = scratch("acct_tenant");
        let mut s = CredentialStore::open(&dir).unwrap();
        assert!(s
            .create_account("tenant_a", "alice", "pw-a", "a@x.io", "Alice A")
            .unwrap());
        assert!(s
            .create_account("tenant_b", "alice", "pw-b", "b@x.io", "Alice B")
            .unwrap());
        assert!(
            s.authenticate("tenant_a", "alice", "pw-b").is_none(),
            "tenant_a's alice doesn't share tenant_b's password"
        );
        assert_eq!(
            s.authenticate("tenant_a", "alice", "pw-a").unwrap().email,
            "a@x.io"
        );
        assert_eq!(
            s.authenticate("tenant_b", "alice", "pw-b").unwrap().email,
            "b@x.io"
        );
    }

    #[test]
    fn group_membership_is_a_get() {
        let dir = scratch("grp");
        let mut s = CredentialStore::open(&dir).unwrap();
        assert!(!s.in_group("t", "admins", "alice"));
        s.add_member("t", "admins", "alice").unwrap();
        assert!(s.in_group("t", "admins", "alice"));
        assert!(!s.in_group("t", "admins", "bob"));
        s.remove_member("t", "admins", "alice").unwrap();
        assert!(!s.in_group("t", "admins", "alice"));
    }

    #[test]
    fn nested_group_membership_resolves_transitively() {
        let dir = scratch("nested_grp");
        let mut s = CredentialStore::open(&dir).unwrap();
        // "backend" is itself a member of "eng" — alice, a member of "backend", should reach "eng".
        rel::write(
            &mut s.rel,
            "t",
            "group:eng",
            "member",
            "group:backend#member",
        )
        .unwrap();
        s.add_member("t", "backend", "alice").unwrap();
        assert!(
            s.in_group("t", "eng", "alice"),
            "alice reaches group:eng via nested group:backend"
        );
        assert!(!s.in_group("t", "eng", "bob"));
    }

    #[test]
    fn tenants_are_isolated() {
        let dir = scratch("tenant_iso");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.add_member("tenant_a", "admins", "alice").unwrap();
        assert!(s.in_group("tenant_a", "admins", "alice"));
        assert!(
            !s.in_group("tenant_b", "admins", "alice"),
            "a grant in tenant_a must not leak into tenant_b"
        );
    }

    #[test]
    fn session_open_verify_close() {
        let dir = scratch("sess");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.create_account("t", "alice", "pw", "", "").unwrap();
        s.create_account("t", "bob", "pw", "", "").unwrap();
        let tok = s.open_session("t", "alice", 60, 1000).unwrap();
        assert_eq!(
            s.verify_session(&tok, 1059),
            Some(("t".to_string(), "alice".to_string()))
        );
        assert!(s.verify_session(&tok, 1060).is_none(), "expired");
        assert!(s.verify_session("se_bogus", 1000).is_none());
        let tok2 = s.open_session("t", "bob", 60, 1000).unwrap();
        assert_eq!(
            s.verify_session(&tok2, 1010),
            Some(("t".to_string(), "bob".to_string()))
        );
        s.close_session(&tok2).unwrap();
        assert!(s.verify_session(&tok2, 1010).is_none(), "closed");
    }

    #[test]
    fn identity_survives_restart() {
        let dir = scratch("acct_restart");
        {
            let mut s = CredentialStore::open(&dir).unwrap();
            s.create_account("t", "alice", "pw", "a@x", "A").unwrap();
            s.add_member("t", "admins", "alice").unwrap();
        }
        let s2 = CredentialStore::open(&dir).unwrap();
        assert!(s2.authenticate("t", "alice", "pw").is_some());
        assert!(s2.in_group("t", "admins", "alice"));
    }

    // ── the columnar face (iotadb) ─────────────────────────────────────────────────────────────

    #[cfg(feature = "columnar")]
    #[test]
    fn accounts_by_tenant_is_a_typed_select() {
        let dir = scratch("columnar_filter");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.create_account("acme", "alice", "pw", "alice@acme.io", "Alice")
            .unwrap();
        s.create_account("acme", "bob", "pw", "bob@acme.io", "Bob")
            .unwrap();
        s.create_account("globex", "carol", "pw", "carol@globex.io", "Carol")
            .unwrap();

        let mut acme: Vec<String> = s
            .accounts_by_tenant("acme")
            .into_iter()
            .map(|a| a.username)
            .collect();
        acme.sort();
        assert_eq!(acme, vec!["alice", "bob"]);

        let globex = s.accounts_by_tenant("globex");
        assert_eq!(globex.len(), 1);
        assert_eq!(globex[0].email, "carol@globex.io");

        assert!(s.accounts_by_tenant("no-such-tenant").is_empty());
    }

    #[cfg(feature = "columnar")]
    #[test]
    fn account_counts_by_tenant_is_a_typed_group_sum() {
        let dir = scratch("columnar_group_sum");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.create_account("acme", "alice", "pw", "a@x", "A").unwrap();
        s.create_account("acme", "bob", "pw", "b@x", "B").unwrap();
        s.create_account("globex", "carol", "pw", "c@x", "C")
            .unwrap();

        let mut counts = s.account_counts_by_tenant();
        counts.sort();
        assert_eq!(
            counts,
            vec![("acme".to_string(), 2), ("globex".to_string(), 1)]
        );
    }

    #[cfg(feature = "columnar")]
    #[test]
    fn deleting_an_account_removes_it_from_the_columnar_index() {
        let dir = scratch("columnar_delete");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.create_account("t", "alice", "pw", "a@x", "A").unwrap();
        s.create_account("t", "bob", "pw", "b@x", "B").unwrap();
        assert_eq!(s.accounts_by_tenant("t").len(), 2);
        s.delete_account("t", "alice").unwrap();
        let remaining = s.accounts_by_tenant("t");
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].username, "bob");
    }

    #[cfg(feature = "columnar")]
    #[test]
    fn columnar_index_rebuilds_from_the_kvlog_on_reopen() {
        // The .kvlog is the durable store; `idx` is in-memory and must be rebuilt from it, not
        // itself persisted — this is the test that proves that rebuild actually happens.
        let dir = scratch("columnar_restart");
        {
            let mut s = CredentialStore::open(&dir).unwrap();
            s.create_account("acme", "alice", "pw", "a@x", "A").unwrap();
            s.create_account("globex", "carol", "pw", "c@x", "C")
                .unwrap();
        }
        let s2 = CredentialStore::open(&dir).unwrap();
        let mut counts = s2.account_counts_by_tenant();
        counts.sort();
        assert_eq!(
            counts,
            vec![("acme".to_string(), 1), ("globex".to_string(), 1)]
        );
        assert_eq!(s2.accounts_by_tenant("acme")[0].username, "alice");
    }

    #[test]
    fn revoke_actor_bumps_the_epoch_and_cannot_be_undone_through_rel_delete() {
        let dir = scratch("revoke_actor_epoch");
        let mut s = CredentialStore::open(&dir).unwrap();
        s.revoke_actor("t", "agent-x").unwrap();
        assert_eq!(s.epoch(), 1);
        assert!(s.is_actor_revoked("t", "agent-x"));
        assert!(s.rel_delete("t", "revoked", "actor", "agent-x").is_err());
        assert!(s.is_actor_revoked("t", "agent-x"));
    }

    #[test]
    fn a_chain_is_invalid_when_any_actor_is_revoked() {
        let dir = scratch("chain_validity");
        let mut s = CredentialStore::open(&dir).unwrap();
        let chain = ["agent-b", "agent-a"]; // current actor first, delegated-from after
        assert!(s.chain_is_valid("acme", chain));
        s.revoke_actor("acme", "agent-c").unwrap();
        assert!(
            s.chain_is_valid("acme", chain),
            "an unrelated actor changes nothing"
        );
        s.revoke_actor("acme", "agent-a").unwrap();
        assert!(
            !s.chain_is_valid("acme", chain),
            "the delegated-from actor breaks the chain"
        );
        let current_only = ["agent-b"];
        assert!(s.chain_is_valid("acme", current_only));
        s.revoke_actor("acme", "agent-b").unwrap();
        assert!(!s.chain_is_valid("acme", current_only));
    }

    #[test]
    fn actor_revocation_is_tenant_scoped_idempotent_and_survives_restart() {
        let dir = scratch("revoke_actor_restart");
        {
            let mut s = CredentialStore::open(&dir).unwrap();
            s.revoke_actor("tenant_a", "agent-x").unwrap();
            s.revoke_actor("tenant_a", "agent-x").unwrap();
            assert!(!s.is_actor_revoked("tenant_b", "agent-x"));
        }
        let s2 = CredentialStore::open(&dir).unwrap();
        assert!(s2.is_actor_revoked("tenant_a", "agent-x"));
        assert!(!s2.is_actor_revoked("tenant_b", "agent-x"));
    }
}

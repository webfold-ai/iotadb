//! P1 — the placement engine's model and the location index (read-only).
//!
//! The lake is content-addressed: a chunk's BLAKE3 hash IS its identity, and the object key
//! it is published under is `chunks/<hash>` (see [`crate::s3_loop`]). There is no second id —
//! no uuid, no sequence number — and this module does not invent one.
//!
//! What the lake cannot answer by itself is the question the placement engine exists for:
//!
//! > **where does this blob live, and how sure are we about each copy?**
//!
//! This module is that answer's model and its read path. It is deliberately **read-only**:
//! `stat` publishes nothing, mutates nothing and repairs nothing. The write path (the S3
//! loop, the lake's seal) is not touched by this module, and this module is not on it.
//!
//! ## The model — four records
//!
//! | record | fields | where each field comes from |
//! |---|---|---|
//! | [`Blob`] | `hash`, `size` | the chunk's BLAKE3 content hash (the identity — the same hash the object key is built from) and the byte length of the content it was taken over |
//! | [`Location`] | `hash`, `backend`, `key`, `state`, `last_verified` | one copy, as the placement writer recorded it: which backend holds it, the object key it sits under, the state the writer last saw, and when it was last verified (unix seconds) |
//! | [`Backend`] | `name`, `endpoint`, `credentials_ref`, `cost_model`, `health` | a store's own configuration: where it is, the *name* of the credential that opens it (never the secret), what a request and a byte-transfer cost it, and the observation that produced its health |
//! | [`Policy`] | `bundle`, `bundle_digest`, `cedar`, `required_copies`, `failure_domains`, `cache_rules` | a **reference** to the ZEN bundle that decides placement (pinned by digest) and to the Cedar policy that authorizes placing it, plus the facts the read path needs |
//!
//! ## What `stat` answers
//!
//! [`LocationIndex::stat`] returns the blob's size, every copy the index records, and the
//! protection status the bound policy asks for. It is `&self`: it opens no socket, writes no
//! file, and changes no record. Every claim it makes about a copy is a **verdict** with a
//! reason, so "we think this copy is fine" is never a silent default:
//!
//! - a copy whose verification is older than the freshness window is **stale**, not good;
//! - a copy whose key does not carry its own hash is **refused**, and protects nothing;
//! - a copy at a backend the index does not know is **refused**;
//! - a blob with no copy at all says **no location** rather than pretending to be protected.
//!
//! ## The ZEN/Cedar boundary — what this module does NOT do
//!
//! In the real system the placement policy is a **ZEN bundle** (telos's rules engine) and the
//! authorization to place is **Cedar** over iotaDB's existing edge face ([`crate::client`]'s
//! `check`). Neither engine is a dependency of this crate — there is no `telos-policy` and no
//! `cedar-policy` in the tree — so P1 does not evaluate them. What P1 does is carry the
//! **reference** (bundle id, bundle digest, Cedar policy id) next to the facts the read path
//! needs, and **validate** it: a policy that names a backend that does not exist is refused
//! when the policy is bound, before an index exists. [`Policy::bind`] is that step; its output
//! ([`BoundPolicy`]) has private fields, so an unbound or invalid policy can never reach
//! `stat`.
//!
//! ## The index is RAM-resident in P1 — named, not hidden
//!
//! P1 does not touch the write path, so there is no durable writer for the location index
//! yet: the index is built from what the caller knows (in P1, a fixture; later, the durable
//! location log the write path writes). It is therefore named for what it is —
//! [`LocationIndex::ephemeral`] — following the house rule that RAM-only state is named at
//! every call site (`resp::new_ephemeral_state()`, `PostingStore::ephemeral()`). This module
//! makes **no durability claim**: nothing here survives a restart until the write path lands.
//!
//! ## The primitive
//!
//! The index is a hashtrinity [`Table`] (`wirefold::Table`), the same face the rest of the
//! crate uses for its tables — not a `HashMap` standing in for a store. The records carry a
//! wire form in the repo's universal term (`wirefold::codec::syntax::SyntaxTerm`, the
//! `AsTerm` conversion) so the durable index that lands with the write path has a form to
//! write; no new serialization format is invented here, and no `serde_json` is added.
//!
//! Keys are read with the borrowed probe (`get_at`), so a `stat` allocates nothing for the
//! lookup itself.

use std::time::{SystemTime, UNIX_EPOCH};

use wirefold::codec::syntax::{
    field, field_list, field_num, field_str, term_str, AsTerm, Atom, SyntaxError, SyntaxTerm,
};
use wirefold::Table;

/// How long a verification is trusted before a copy is reported **stale**.
///
/// A copy is verified when the writer reads it back (or checks the object head) and records
/// the time. One hour is the window: long enough that a busy store is not re-verified on
/// every read, short enough that a silently-lost object is caught within the hour. The
/// window is the index's configuration ([`LocationIndex::with_verify_ttl`]), not a policy
/// field: it is how sure the *read path* is, not where the copies go.
pub const DEFAULT_VERIFICATION_TTL_SECS: u64 = 3600;

// ─── blob ──────────────────────────────────────────────────────────────────────

/// A blob: the chunk being placed.
///
/// The hash is the BLAKE3 content hash — the same identity the object key is built from
/// (`chunks/<hash>`) — and `size` is the byte length of the content it was taken over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Blob {
    /// The BLAKE3 content hash, lowercase hex. This is the blob's identity.
    pub hash: String,
    /// The blob's size in bytes.
    pub size: u64,
}

// ─── location ──────────────────────────────────────────────────────────────────

/// The state a writer last recorded for one copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocationState {
    /// The writer saw the object at the key.
    Present,
    /// The writer looked and the object was not there.
    Missing,
    /// The writer read the object back and its bytes did not hash to the copy's hash.
    Corrupt,
}

/// One copy of a blob: where it is, in what state, and when it was last verified.
///
/// `key` is the object key the copy sits under. The rule that makes a copy meaningful is
/// that **the key carries the hash**: the key names this blob and no other. Two shapes
/// carry a hash in this repo — the wire's `chunks/<hash>` (`crate::s3_loop`, where the chunk
/// hash *is* the object key) and the lake's on-disk `chunks/<hash[..2]>/<hash[2..]>`
/// (`crate::chunk_path`). A key that names some other object is refused, not counted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    /// The hash of the blob this copy holds.
    pub hash: String,
    /// The name of the backend that holds the copy.
    pub backend: String,
    /// The object key the copy lives under.
    pub key: String,
    /// The state the writer last recorded.
    pub state: LocationState,
    /// When the copy was last verified (unix seconds), if it ever was.
    pub last_verified: Option<u64>,
}

// ─── backend ───────────────────────────────────────────────────────────────────

/// What a backend costs: two integer counters, no floats.
///
/// A float cost would make the planner's choice depend on rounding, and the placement
/// decision is one we want reproducible. Units are micro-units (1_000_000 = 1 unit) of a
/// currency-neutral cost unit, so a backend of any currency can be expressed without
/// pretending to be comparable to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CostModel {
    /// The cost of one request against this backend, in micro-units.
    pub per_request: u64,
    /// The cost of one transfer (one byte, or one accounted unit of transfer), in micro-units.
    pub per_transfer: u64,
}

/// How healthy a backend is, **with the observation that produced the answer**.
///
/// A health state without its evidence is a guess; the observation string is what a reader
/// (or the next writer) needs to decide whether to trust it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Health {
    /// The state itself.
    pub state: HealthState,
    /// When the observation was made (unix seconds), if it was timed.
    pub observed_at: Option<u64>,
    /// What was observed, in the writer's words (`"HEAD 200"`, `"connect timeout"`).
    pub observation: String,
}

/// A backend's health state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthState {
    /// The last observation was a success.
    Healthy,
    /// The backend answers, but not well (slow, partial, retrying).
    Degraded,
    /// The last observation failed: the backend is not serving.
    Unavailable,
    /// Nobody has observed this backend yet.
    Unknown,
}

/// A store the lake can place copies in.
///
/// `name` is the backend's identity — the name a [`Location`] and a [`Policy`] refer to it
/// by. `credentials_ref` is the *name* of the credential, never the secret: the secret
/// stays in the credential plane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backend {
    /// The backend's name — its identity in locations and policies.
    pub name: String,
    /// Where the backend lives (an endpoint URL).
    pub endpoint: String,
    /// The name of the credential that opens this backend.
    pub credentials_ref: String,
    /// What the backend costs.
    pub cost_model: CostModel,
    /// What was last observed about the backend.
    pub health: Health,
}

// ─── policy ────────────────────────────────────────────────────────────────────

/// A failure domain: the backends that share a failure.
///
/// Two copies in one domain are one failure domain's worth of protection — that is the whole
/// point of naming them. A backend belongs to **at most one** domain; a policy that puts
/// one backend in two domains is refused ([`PolicyError::BackendInTwoDomains`]), because
/// otherwise a single copy would silently count as two domains' worth of spread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailureDomain {
    /// The domain's name.
    pub name: String,
    /// The backends in the domain.
    pub backends: Vec<String>,
}

/// A cache rule: which backend serves as a cache tier, and how long a cached copy may be
/// trusted before it is re-verified.
///
/// The lifecycle itself (promotion, eviction) belongs to the later placement work; P1
/// carries the rule and validates the backend it names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheRule {
    /// The backend that serves cached copies.
    pub backend: String,
    /// How long a cached copy may be trusted, in seconds.
    pub ttl_secs: u64,
}

/// The placement policy: a **reference** to the rules, plus the facts the read path needs.
///
/// `bundle` and `bundle_digest` name the ZEN bundle that decides placement (the digest
/// pins *which* bundle: a policy that names a bundle id without its digest cannot be told
/// apart from a later edit of the same bundle). `cedar` names the Cedar policy that
/// authorizes placing. This crate does not evaluate either (see the module docs for the
/// boundary), so the facts the read path needs — how many copies, which failure domains,
/// which cache rules — are carried alongside the reference.
///
/// The facts are the bundle's *resolved output*, not this crate's opinion: when the ZEN
/// engine lands, it produces them, and [`Policy::bind`] is where they are checked against
/// the backends that exist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// The ZEN bundle that decides placement.
    pub bundle: String,
    /// The digest of that bundle's content — which version of it was bound.
    pub bundle_digest: String,
    /// The Cedar policy that authorizes placing.
    pub cedar: String,
    /// How many copies must exist for a blob to be protected.
    pub required_copies: usize,
    /// The failure domains the copies are spread across.
    pub failure_domains: Vec<FailureDomain>,
    /// The cache rules.
    pub cache_rules: Vec<CacheRule>,
}

/// Why a policy was refused.
///
/// Every one of these is a refusal at **bind time** — before an index exists — so a policy
/// that names a backend that is not there never reaches a read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PolicyError {
    /// The policy names a backend that is not in the registry.
    #[error("policy names a backend that does not exist: {name}")]
    UnknownBackend {
        /// The name that could not be resolved.
        name: String,
    },
    /// The policy names the same failure domain twice.
    #[error("policy names the failure domain {name} twice")]
    DuplicateDomain {
        /// The repeated domain name.
        name: String,
    },
    /// The policy puts one backend in two failure domains, which would let one copy count
    /// as two domains' worth of spread.
    #[error("backend {backend} is in two failure domains ({first} and {second}); one copy cannot be two domains")]
    BackendInTwoDomains {
        /// The backend that appears twice.
        backend: String,
        /// The first domain it was found in.
        first: String,
        /// The second domain it was found in.
        second: String,
    },
    /// The policy requires no copies at all, which would make every blob trivially
    /// protected.
    #[error("policy requires {required} copies; a policy must require at least one")]
    NoCopies {
        /// The required-copies count that was refused.
        required: usize,
    },
}

/// A backend name that has been resolved against the registry.
///
/// The field is private: a `BackendId` can only be built by [`Policy::bind`], and only for
/// a backend that exists. A bound policy therefore cannot carry a backend that is not
/// there — the invalid state is unrepresentable, not merely checked.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BackendId(String);

impl BackendId {
    /// The backend's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.0
    }
}

/// A failure domain whose backends all resolve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundDomain {
    name: String,
    backends: Vec<BackendId>,
}

impl BoundDomain {
    /// The domain's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The backends in the domain.
    #[must_use]
    pub fn backends(&self) -> &[BackendId] {
        &self.backends
    }
}

/// A cache rule whose backend resolves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundCacheRule {
    backend: BackendId,
    ttl_secs: u64,
}

impl BoundCacheRule {
    /// The cache backend.
    #[must_use]
    pub fn backend(&self) -> &BackendId {
        &self.backend
    }
    /// How long a cached copy may be trusted, in seconds.
    #[must_use]
    pub fn ttl_secs(&self) -> u64 {
        self.ttl_secs
    }
}

/// A policy that has been checked against the backends that exist.
///
/// Every field is private and there is no public constructor: the only way to hold one is
/// [`Policy::bind`], which refuses a policy that names an unknown backend, a backend in two
/// failure domains, a repeated domain, or a policy that requires no copies at all.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundPolicy {
    bundle: String,
    bundle_digest: String,
    cedar: String,
    required_copies: usize,
    domains: Vec<BoundDomain>,
    cache_rules: Vec<BoundCacheRule>,
}

impl BoundPolicy {
    /// The ZEN bundle this policy came from.
    #[must_use]
    pub fn bundle(&self) -> &str {
        &self.bundle
    }
    /// The digest of that bundle.
    #[must_use]
    pub fn bundle_digest(&self) -> &str {
        &self.bundle_digest
    }
    /// The Cedar policy that authorizes placing under this bundle.
    #[must_use]
    pub fn cedar(&self) -> &str {
        &self.cedar
    }
    /// How many copies must exist for a blob to be protected.
    #[must_use]
    pub fn required_copies(&self) -> usize {
        self.required_copies
    }
    /// How many distinct failure domains the copies must be spread across.
    ///
    /// `min(required_copies, domains)`: a policy that requires three copies in one domain
    /// cannot be spread any further than one domain, and a policy that requires two copies
    /// across three domains only has to reach two of them.
    #[must_use]
    pub fn required_domains(&self) -> usize {
        self.required_copies.min(self.domains.len())
    }
    /// The bound failure domains.
    #[must_use]
    pub fn domains(&self) -> &[BoundDomain] {
        &self.domains
    }
    /// The bound cache rules.
    #[must_use]
    pub fn cache_rules(&self) -> &[BoundCacheRule] {
        &self.cache_rules
    }
    /// The failure domain that holds `backend`, if the policy places it in one.
    #[must_use]
    pub fn domain_of(&self, backend: &str) -> Option<&str> {
        self.domains
            .iter()
            .find(|d| d.backends.iter().any(|b| b.name() == backend))
            .map(|d| d.name.as_str())
    }
}

impl Policy {
    /// Bind the policy against the backends that exist, resolving every backend name it
    /// names into a [`BackendId`].
    ///
    /// This is the refusal point. A policy that names a backend the registry does not have
    /// is **refused here** — at bind time, once, before an index exists — and never
    /// silently accepted at query time. The same goes for a policy that puts one backend in
    /// two failure domains (one copy would count as two domains' worth of spread), for a
    /// repeated domain name, and for a policy that requires no copies at all.
    ///
    /// Note the honest limit: this is a *runtime* check, because the backend registry and
    /// the ZEN bundle are runtime data — no rustc-time check is possible over data that
    /// does not exist at compile time. What the type system does give us is that the
    /// result cannot be forged: [`BoundPolicy`] has private fields and no public
    /// constructor, so a policy that was not bound cannot reach a read.
    pub fn bind(&self, backends: &[Backend]) -> Result<BoundPolicy, PolicyError> {
        if self.required_copies == 0 {
            return Err(PolicyError::NoCopies {
                required: self.required_copies,
            });
        }

        let known = |name: &str| backends.iter().any(|b| b.name == name);

        let mut domains: Vec<BoundDomain> = Vec::with_capacity(self.failure_domains.len());
        let mut domain_names: Vec<String> = Vec::with_capacity(self.failure_domains.len());
        // (backend, domain) pairs, so a backend claimed by two domains is caught.
        let mut owners: Vec<(String, String)> = Vec::new();

        for domain in &self.failure_domains {
            if domain_names.iter().any(|n| n == &domain.name) {
                return Err(PolicyError::DuplicateDomain {
                    name: domain.name.clone(),
                });
            }
            domain_names.push(domain.name.clone());

            let mut ids: Vec<BackendId> = Vec::with_capacity(domain.backends.len());
            for backend in &domain.backends {
                if !known(backend) {
                    return Err(PolicyError::UnknownBackend {
                        name: backend.clone(),
                    });
                }
                if let Some((_, first)) = owners.iter().find(|(b, _)| b == backend) {
                    return Err(PolicyError::BackendInTwoDomains {
                        backend: backend.clone(),
                        first: first.clone(),
                        second: domain.name.clone(),
                    });
                }
                owners.push((backend.clone(), domain.name.clone()));
                ids.push(BackendId(backend.clone()));
            }
            domains.push(BoundDomain {
                name: domain.name.clone(),
                backends: ids,
            });
        }

        let mut cache_rules: Vec<BoundCacheRule> = Vec::with_capacity(self.cache_rules.len());
        for rule in &self.cache_rules {
            if !known(&rule.backend) {
                return Err(PolicyError::UnknownBackend {
                    name: rule.backend.clone(),
                });
            }
            cache_rules.push(BoundCacheRule {
                backend: BackendId(rule.backend.clone()),
                ttl_secs: rule.ttl_secs,
            });
        }

        Ok(BoundPolicy {
            bundle: self.bundle.clone(),
            bundle_digest: self.bundle_digest.clone(),
            cedar: self.cedar.clone(),
            required_copies: self.required_copies,
            domains,
            cache_rules,
        })
    }
}

// ─── the read answer ───────────────────────────────────────────────────────────

/// What we make of one copy.
///
/// Every copy the index records gets a verdict, and only [`CopyVerdict::Good`] counts
/// toward protection. There is no "assume fine" arm: a copy that is not known to be good
/// says why it is not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyVerdict {
    /// Present, key-consistent, at a known backend, and verified inside the freshness
    /// window. It counts toward protection.
    Good,
    /// Present and key-consistent, but the last verification is older than the freshness
    /// window. We say it is stale; we do not report it as good, and it does not count.
    Stale,
    /// Present and key-consistent, but never verified. We do not know that it is there.
    Unconfirmed,
    /// The writer last saw the copy missing.
    Missing,
    /// The writer last saw the copy corrupt (its bytes did not hash to the copy's hash).
    Corrupt,
    /// The copy is refused: it protects nothing, and this is why.
    Refused(Refusal),
}

/// Why a copy was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The key does not carry the copy's own hash: the object the key names is not this
    /// blob, so the record cannot be trusted to be a copy of it at all.
    KeyHashMismatch,
    /// The copy names a backend the index does not know, so nothing can be said about it.
    UnknownBackend,
}

/// One copy, as the read path sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocationView {
    /// The backend that holds (or should hold) the copy.
    pub backend: String,
    /// The object key the copy lives under.
    pub key: String,
    /// The state the writer last recorded.
    pub state: LocationState,
    /// When the copy was last verified (unix seconds), if ever.
    pub last_verified: Option<u64>,
    /// What we make of it.
    pub verdict: CopyVerdict,
}

/// Whether a blob's copies satisfy the bound policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtectionStatus {
    /// The index has never heard of this hash: no blob record, no copies.
    Unknown,
    /// The blob is known, but no copy of it is recorded anywhere.
    NoLocation,
    /// Copies exist, but the policy is not satisfied: not enough good copies, or not
    /// spread across enough failure domains.
    Insufficient {
        /// How many copies are good (present, key-consistent, verified inside the window).
        good_copies: usize,
        /// How many the policy requires.
        required_copies: usize,
        /// How many distinct failure domains hold a good copy.
        domains_covered: usize,
        /// How many distinct failure domains the policy requires.
        required_domains: usize,
    },
    /// The policy is satisfied.
    Satisfied {
        /// How many copies are good.
        good_copies: usize,
        /// How many the policy requires.
        required_copies: usize,
        /// How many distinct failure domains hold a good copy.
        domains_covered: usize,
        /// How many distinct failure domains the policy requires.
        required_domains: usize,
    },
}

/// The answer to "where is this blob, and how sure are we about each copy?".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stat {
    /// The hash that was asked about.
    pub hash: String,
    /// The blob's size in bytes, when the index knows the blob. `None` for a hash the index
    /// has never seen.
    pub size: Option<u64>,
    /// Every copy the index records for this hash, with a verdict on each.
    pub locations: Vec<LocationView>,
    /// Whether the copies satisfy the bound policy.
    pub protection: ProtectionStatus,
}

// ─── the location index ────────────────────────────────────────────────────────

/// The location index: hash → the copies of it, plus the blobs, the backends and the
/// bound policy the read path needs.
///
/// **RAM-RESIDENT IN P1.** There is no durable writer for the location index yet (P1 does
/// not touch the write path), so the index is built from what the caller knows and does not
/// survive a restart. It is named for that at every call site: [`LocationIndex::ephemeral`].
#[derive(Clone, Debug)]
pub struct LocationIndex {
    /// hash → the blob's size.
    blobs: Table<String, Blob>,
    /// hash → every copy recorded for it.
    locations: Table<String, Vec<Location>>,
    /// backend name → the backend.
    backends: Table<String, Backend>,
    /// The policy, already checked against the backends above.
    policy: BoundPolicy,
    /// How long a verification is trusted.
    verify_ttl_secs: u64,
}

impl LocationIndex {
    /// Build an index over `backends`, under `policy`.
    ///
    /// The policy is **bound** here, once: a policy that names a backend that does not
    /// exist is refused at this point ([`PolicyError`]), so an index never exists with a
    /// policy it could not honour.
    ///
    /// RAM-only in P1 — see the module docs.
    pub fn ephemeral(backends: Vec<Backend>, policy: Policy) -> Result<Self, PolicyError> {
        let bound = policy.bind(&backends)?;
        let mut backends_table: Table<String, Backend> = Table::new();
        for backend in backends {
            backends_table.insert_merge_last_write(backend.name.clone(), backend);
        }
        Ok(Self {
            blobs: Table::new(),
            locations: Table::new(),
            backends: backends_table,
            policy: bound,
            verify_ttl_secs: DEFAULT_VERIFICATION_TTL_SECS,
        })
    }

    /// Set how long a verification is trusted before a copy is reported stale.
    #[must_use]
    pub fn with_verify_ttl(mut self, secs: u64) -> Self {
        self.verify_ttl_secs = secs;
        self
    }

    /// Record a blob: its hash and its size.
    pub fn insert_blob(&mut self, blob: Blob) {
        self.blobs.insert_merge_last_write(blob.hash.clone(), blob);
    }

    /// Record one copy.
    ///
    /// A copy is identified by its (hash, backend) pair: recording a second copy for the
    /// same pair replaces the first (last write wins), so the index never holds two
    /// conflicting claims about the same copy.
    ///
    /// Note what this does **not** do: it does not check that the key carries the hash.
    /// The index is a record of what the writer claimed; the read path is where a claim is
    /// judged (see [`LocationIndex::stat_at`]). Repairing a bad record is the write path's
    /// job, not this module's.
    pub fn insert_location(&mut self, location: Location) {
        let hash = location.hash.clone();
        let backend = location.backend.clone();
        self.locations
            .insert_with(hash, vec![location], |new, mut old| {
                old.retain(|l| l.backend != backend);
                old.extend(new);
                old
            });
    }

    /// The backend with this name, if the index knows it.
    #[must_use]
    pub fn backend(&self, name: &str) -> Option<&Backend> {
        self.backends.get_at(name)
    }

    /// The bound policy.
    #[must_use]
    pub fn policy(&self) -> &BoundPolicy {
        &self.policy
    }

    /// The blob record for a hash, if the index knows it.
    #[must_use]
    pub fn blob(&self, hash: &str) -> Option<&Blob> {
        self.blobs.get_at(hash)
    }

    /// Every copy recorded for a hash.
    #[must_use]
    pub fn copies(&self, hash: &str) -> &[Location] {
        self.locations
            .get_at(hash)
            .map_or(&[] as &[Location], Vec::as_slice)
    }

    /// The read answer, at the wall clock.
    ///
    /// Read-only: this opens no socket, writes no file and changes no record. Use
    /// [`LocationIndex::stat_at`] when the answer must be reproducible.
    #[must_use]
    pub fn stat(&self, hash: &str) -> Stat {
        self.stat_at(hash, now_secs())
    }

    /// The read answer, at a given time (unix seconds).
    ///
    /// The clock is a parameter so the answer is reproducible: a test can ask "what did
    /// this index know at second T?" and get the same answer every time.
    #[must_use]
    pub fn stat_at(&self, hash: &str, now: u64) -> Stat {
        let size = self.blobs.get_at(hash).map(|b| b.size);
        let copies = self.copies(hash);

        let mut locations = Vec::with_capacity(copies.len());
        let mut good_copies = 0usize;
        // The distinct policy domains that hold at least one good copy. A domain is a
        // failure domain: two copies in one domain are one domain's worth of protection.
        let mut covered: Vec<&str> = Vec::new();

        for copy in copies {
            let verdict = self.verdict_for(copy, now);
            if verdict == CopyVerdict::Good {
                good_copies += 1;
                if let Some(domain) = self.policy.domain_of(&copy.backend) {
                    if !covered.contains(&domain) {
                        covered.push(domain);
                    }
                }
            }
            locations.push(LocationView {
                backend: copy.backend.clone(),
                key: copy.key.clone(),
                state: copy.state,
                last_verified: copy.last_verified,
                verdict,
            });
        }

        let domains_covered = covered.len();
        let required_copies = self.policy.required_copies();
        let required_domains = self.policy.required_domains();

        let protection = if locations.is_empty() {
            if size.is_none() {
                ProtectionStatus::Unknown
            } else {
                ProtectionStatus::NoLocation
            }
        } else if good_copies >= required_copies && domains_covered >= required_domains {
            ProtectionStatus::Satisfied {
                good_copies,
                required_copies,
                domains_covered,
                required_domains,
            }
        } else {
            ProtectionStatus::Insufficient {
                good_copies,
                required_copies,
                domains_covered,
                required_domains,
            }
        };

        Stat {
            hash: hash.to_string(),
            size,
            locations,
            protection,
        }
    }

    /// What we make of one copy, at a given time.
    fn verdict_for(&self, copy: &Location, now: u64) -> CopyVerdict {
        // A key that does not carry the copy's own hash names some other object. The
        // record cannot be trusted to be a copy of this blob, so it is refused outright.
        if !key_carries_hash(&copy.key, &copy.hash) {
            return CopyVerdict::Refused(Refusal::KeyHashMismatch);
        }
        // A copy at a backend this index has never heard of: nothing can be said about it.
        if self.backends.get_at(copy.backend.as_str()).is_none() {
            return CopyVerdict::Refused(Refusal::UnknownBackend);
        }
        match copy.state {
            LocationState::Missing => CopyVerdict::Missing,
            LocationState::Corrupt => CopyVerdict::Corrupt,
            LocationState::Present => match copy.last_verified {
                None => CopyVerdict::Unconfirmed,
                Some(at) => {
                    let age = now.saturating_sub(at);
                    if age <= self.verify_ttl_secs {
                        CopyVerdict::Good
                    } else {
                        CopyVerdict::Stale
                    }
                }
            },
        }
    }
}

/// Does this object key carry this hash?
///
/// The rule is prefix-agnostic and shape-agnostic on purpose, because the repo has **two**
/// shapes that carry a hash:
///
/// - the **wire** shape, `chunks/<hash>` — the object key the S3 loop publishes under
///   (`crate::s3_loop`: the chunk hash *is* the object key);
/// - the **on-disk** shape, `chunks/<hash[..2]>/<hash[2..]>` — the lake's own chunk path
///   (`crate::chunk_path`, `src/lib.rs`), the layout `load_from_dir` indexes and the one
///   `seal_to_dir` writes.
///
/// So a key carries the hash when its **last segment is the hash** (the wire shape, and a
/// bare hash), or when its **last two segments concatenate to the hash** (the on-disk
/// shape). Anything else — a key under another blob's hash, a temporary name, an empty
/// key — does not carry the hash.
#[must_use]
pub fn key_carries_hash(key: &str, hash: &str) -> bool {
    let mut segments = key.rsplit('/');
    let last = segments.next().unwrap_or_default();
    if last == hash {
        return true;
    }
    // The on-disk shape: `chunks/<hash[..2]>/<hash[2..]>` — the last two segments together
    // are the hash, split by the bucket directory.
    match segments.next() {
        Some(bucket) => {
            !bucket.is_empty()
                && hash.len() == bucket.len() + last.len()
                && hash.starts_with(bucket)
                && &hash[bucket.len()..] == last
        }
        None => false,
    }
}

/// The wall clock, in unix seconds.
fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ─── the records' wire form ─────────────────────────────────────────────────────
//
// The records carry a wire form in the repo's universal term (`wirefold::codec::syntax`),
// so the durable index that lands with the write path has a form to write. This is not a
// new format: it is the same `SyntaxTerm` the rest of the tree speaks, and no
// `serde_json` is added anywhere near it.

fn term_fields(term: &SyntaxTerm) -> Result<&[(String, SyntaxTerm)], SyntaxError> {
    match term {
        SyntaxTerm::Bu(fields) => Ok(fields),
        _ => Err(SyntaxError::new("expected a field map")),
    }
}

fn str_field(fields: &[(String, SyntaxTerm)], key: &str) -> Result<String, SyntaxError> {
    Ok(field_str(fields, key)?.to_string())
}

fn u64_field(fields: &[(String, SyntaxTerm)], key: &str) -> Result<u64, SyntaxError> {
    field_num(fields, key)?
        .parse::<u64>()
        .map_err(|_| SyntaxError::new(format!("field {key} is not a u64")))
}

fn opt_u64_field(fields: &[(String, SyntaxTerm)], key: &str) -> Result<Option<u64>, SyntaxError> {
    match field(fields, key) {
        None | Some(SyntaxTerm::Nb) => Ok(None),
        Some(SyntaxTerm::B(Atom::Num(s))) => s
            .parse::<u64>()
            .map(Some)
            .map_err(|_| SyntaxError::new(format!("field {key} is not a u64"))),
        Some(_) => Err(SyntaxError::new(format!("field {key} is not a number"))),
    }
}

fn num_term(v: u64) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Num(v.to_string()))
}

fn str_term(v: &str) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Str(v.to_string()))
}

impl AsTerm for Blob {
    fn to_term(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            ("hash".into(), str_term(&self.hash)),
            ("size".into(), num_term(self.size)),
        ])
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, SyntaxError> {
        let fields = term_fields(term)?;
        Ok(Blob {
            hash: str_field(fields, "hash")?,
            size: u64_field(fields, "size")?,
        })
    }
}

impl AsTerm for Location {
    fn to_term(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            ("hash".into(), str_term(&self.hash)),
            ("backend".into(), str_term(&self.backend)),
            ("key".into(), str_term(&self.key)),
            ("state".into(), str_term(location_state_name(self.state))),
            (
                "last_verified".into(),
                match self.last_verified {
                    Some(v) => num_term(v),
                    None => SyntaxTerm::Nb,
                },
            ),
        ])
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, SyntaxError> {
        let fields = term_fields(term)?;
        Ok(Location {
            hash: str_field(fields, "hash")?,
            backend: str_field(fields, "backend")?,
            key: str_field(fields, "key")?,
            state: location_state_from_name(&str_field(fields, "state")?)?,
            last_verified: opt_u64_field(fields, "last_verified")?,
        })
    }
}

impl AsTerm for Backend {
    fn to_term(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            ("name".into(), str_term(&self.name)),
            ("endpoint".into(), str_term(&self.endpoint)),
            ("credentials_ref".into(), str_term(&self.credentials_ref)),
            (
                "cost_model".into(),
                SyntaxTerm::Bu(vec![
                    ("per_request".into(), num_term(self.cost_model.per_request)),
                    (
                        "per_transfer".into(),
                        num_term(self.cost_model.per_transfer),
                    ),
                ]),
            ),
            (
                "health".into(),
                SyntaxTerm::Bu(vec![
                    (
                        "state".into(),
                        str_term(health_state_name(self.health.state)),
                    ),
                    (
                        "observed_at".into(),
                        match self.health.observed_at {
                            Some(v) => num_term(v),
                            None => SyntaxTerm::Nb,
                        },
                    ),
                    ("observation".into(), str_term(&self.health.observation)),
                ]),
            ),
        ])
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, SyntaxError> {
        let fields = term_fields(term)?;
        let cost = term_fields(
            field(fields, "cost_model")
                .ok_or_else(|| SyntaxError::new("missing field cost_model"))?,
        )?;
        let health = term_fields(
            field(fields, "health").ok_or_else(|| SyntaxError::new("missing field health"))?,
        )?;
        Ok(Backend {
            name: str_field(fields, "name")?,
            endpoint: str_field(fields, "endpoint")?,
            credentials_ref: str_field(fields, "credentials_ref")?,
            cost_model: CostModel {
                per_request: u64_field(cost, "per_request")?,
                per_transfer: u64_field(cost, "per_transfer")?,
            },
            health: Health {
                state: health_state_from_name(&str_field(health, "state")?)?,
                observed_at: opt_u64_field(health, "observed_at")?,
                observation: str_field(health, "observation")?,
            },
        })
    }
}

impl AsTerm for Policy {
    fn to_term(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            ("bundle".into(), str_term(&self.bundle)),
            ("bundle_digest".into(), str_term(&self.bundle_digest)),
            ("cedar".into(), str_term(&self.cedar)),
            (
                "required_copies".into(),
                num_term(self.required_copies as u64),
            ),
            (
                "failure_domains".into(),
                SyntaxTerm::Fourth(
                    self.failure_domains
                        .iter()
                        .map(|d| {
                            SyntaxTerm::Bu(vec![
                                ("name".into(), str_term(&d.name)),
                                (
                                    "backends".into(),
                                    SyntaxTerm::Fourth(
                                        d.backends.iter().map(|b| str_term(b)).collect(),
                                    ),
                                ),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "cache_rules".into(),
                SyntaxTerm::Fourth(
                    self.cache_rules
                        .iter()
                        .map(|r| {
                            SyntaxTerm::Bu(vec![
                                ("backend".into(), str_term(&r.backend)),
                                ("ttl_secs".into(), num_term(r.ttl_secs)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }

    fn from_term(term: &SyntaxTerm) -> Result<Self, SyntaxError> {
        let fields = term_fields(term)?;
        let mut failure_domains = Vec::new();
        for domain in field_list(fields, "failure_domains")? {
            let df = term_fields(domain)?;
            let mut backends = Vec::new();
            for backend in field_list(df, "backends")? {
                backends.push(term_str(backend)?.to_string());
            }
            failure_domains.push(FailureDomain {
                name: str_field(df, "name")?,
                backends,
            });
        }
        let mut cache_rules = Vec::new();
        for rule in field_list(fields, "cache_rules")? {
            let rf = term_fields(rule)?;
            cache_rules.push(CacheRule {
                backend: str_field(rf, "backend")?,
                ttl_secs: u64_field(rf, "ttl_secs")?,
            });
        }
        Ok(Policy {
            bundle: str_field(fields, "bundle")?,
            bundle_digest: str_field(fields, "bundle_digest")?,
            cedar: str_field(fields, "cedar")?,
            required_copies: u64_field(fields, "required_copies")? as usize,
            failure_domains,
            cache_rules,
        })
    }
}

fn location_state_name(state: LocationState) -> &'static str {
    match state {
        LocationState::Present => "present",
        LocationState::Missing => "missing",
        LocationState::Corrupt => "corrupt",
    }
}

fn location_state_from_name(name: &str) -> Result<LocationState, SyntaxError> {
    match name {
        "present" => Ok(LocationState::Present),
        "missing" => Ok(LocationState::Missing),
        "corrupt" => Ok(LocationState::Corrupt),
        other => Err(SyntaxError::new(format!("unknown location state {other}"))),
    }
}

fn health_state_name(state: HealthState) -> &'static str {
    match state {
        HealthState::Healthy => "healthy",
        HealthState::Degraded => "degraded",
        HealthState::Unavailable => "unavailable",
        HealthState::Unknown => "unknown",
    }
}

fn health_state_from_name(name: &str) -> Result<HealthState, SyntaxError> {
    match name {
        "healthy" => Ok(HealthState::Healthy),
        "degraded" => Ok(HealthState::Degraded),
        "unavailable" => Ok(HealthState::Unavailable),
        "unknown" => Ok(HealthState::Unknown),
        other => Err(SyntaxError::new(format!("unknown health state {other}"))),
    }
}

// ─── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A fixed instant, so every answer below is reproducible.
    const NOW: u64 = 1_700_000_000;
    /// A blob hash — the BLAKE3 content hash of `b"blob a"`, the function the lake hashes
    /// chunks with. The model's one identity is the content hash.
    const HASH_A: &str = "4688a6cb2e9baf08c39c80ac46b910a66021ff1beafef57779366e2559bd2682";
    /// Another blob hash — the BLAKE3 content hash of `b"blob b"`.
    const HASH_B: &str = "81b5326875d8cc729b448cd702205c6b5a60b55dd71f6cd933cbd27e243c6d77";

    fn backend(name: &str) -> Backend {
        Backend {
            name: name.to_string(),
            endpoint: format!("https://{name}.example.invalid"),
            credentials_ref: format!("creds/{name}"),
            cost_model: CostModel {
                per_request: 1,
                per_transfer: 2,
            },
            health: Health {
                state: HealthState::Healthy,
                observed_at: Some(NOW),
                observation: "HEAD 200".to_string(),
            },
        }
    }

    fn policy() -> Policy {
        Policy {
            bundle: "zen://placement/default".to_string(),
            bundle_digest: "blake3:0f1e2d3c".to_string(),
            cedar: "cedar://placement/default".to_string(),
            required_copies: 2,
            failure_domains: vec![
                FailureDomain {
                    name: "rack-a".to_string(),
                    backends: vec!["b1".to_string()],
                },
                FailureDomain {
                    name: "rack-b".to_string(),
                    backends: vec!["b2".to_string()],
                },
            ],
            cache_rules: vec![CacheRule {
                backend: "b1".to_string(),
                ttl_secs: 300,
            }],
        }
    }

    fn index() -> LocationIndex {
        let mut index = LocationIndex::ephemeral(vec![backend("b1"), backend("b2")], policy())
            .expect("the fixture policy binds");
        index.insert_blob(Blob {
            hash: HASH_A.to_string(),
            size: 4096,
        });
        index
    }

    fn copy(hash: &str, backend: &str, key: &str, last_verified: Option<u64>) -> Location {
        Location {
            hash: hash.to_string(),
            backend: backend.to_string(),
            key: key.to_string(),
            state: LocationState::Present,
            last_verified,
        }
    }

    // ── the five required behaviours ───────────────────────────────────────────

    /// BEHAVIOUR 1: `stat` returns the size, the locations and the protection status.
    ///
    /// NEGATIVE CONTROL: make `stat_at` return an empty `locations` (or drop the size), and
    /// this test fails: the answer stops naming where the blob is.
    #[test]
    fn stat_returns_size_locations_and_protection() {
        let mut index = index();
        index.insert_location(copy(HASH_A, "b1", &format!("chunks/{HASH_A}"), Some(NOW)));
        index.insert_location(copy(HASH_A, "b2", &format!("chunks/{HASH_A}"), Some(NOW)));

        let stat = index.stat_at(HASH_A, NOW);

        assert_eq!(stat.hash, HASH_A);
        assert_eq!(
            stat.size,
            Some(4096),
            "the size must come from the blob record"
        );
        assert_eq!(stat.locations.len(), 2, "both copies must be reported");
        assert_eq!(
            stat.protection,
            ProtectionStatus::Satisfied {
                good_copies: 2,
                required_copies: 2,
                domains_covered: 2,
                required_domains: 2,
            },
            "two fresh copies in two failure domains satisfy the policy"
        );

        // The per-copy view carries what the record says, and the verdict.
        let first = &stat.locations[0];
        assert_eq!(first.backend, "b1");
        assert_eq!(first.key, format!("chunks/{HASH_A}"));
        assert_eq!(first.state, LocationState::Present);
        assert_eq!(first.last_verified, Some(NOW));
        assert_eq!(first.verdict, CopyVerdict::Good);
    }

    /// BEHAVIOUR 2: a location whose `last_verified` is stale says so, rather than
    /// reporting it as good.
    ///
    /// NEGATIVE CONTROL: treat a stale copy as fresh (drop the freshness window in
    /// `verdict_for`), and this test fails: the copy is reported `Good` and the blob is
    /// reported protected while nobody has looked at it for over an hour.
    #[test]
    fn a_stale_location_says_it_is_stale() {
        let mut index = index();
        let stale_at = NOW - (DEFAULT_VERIFICATION_TTL_SECS + 1);
        index.insert_location(copy(
            HASH_A,
            "b1",
            &format!("chunks/{HASH_A}"),
            Some(stale_at),
        ));

        let stat = index.stat_at(HASH_A, NOW);

        assert_eq!(
            stat.locations[0].verdict,
            CopyVerdict::Stale,
            "a copy last verified {}s ago (window {DEFAULT_VERIFICATION_TTL_SECS}s) must say it is stale",
            NOW - stale_at
        );
        assert_eq!(
            stat.protection,
            ProtectionStatus::Insufficient {
                good_copies: 0,
                required_copies: 2,
                domains_covered: 0,
                required_domains: 2,
            },
            "a stale copy does not protect anything"
        );
    }

    /// BEHAVIOUR 3: a hash with no location says so.
    ///
    /// NEGATIVE CONTROL: report `Unknown` (or `Satisfied`) for a blob with no copies, and
    /// this test fails: a blob that exists nowhere is passed off as protected.
    #[test]
    fn a_hash_with_no_location_says_so() {
        let index = index(); // the blob is known; no copy of it is recorded.

        let stat = index.stat_at(HASH_A, NOW);

        assert!(stat.locations.is_empty(), "no copy is recorded");
        assert_eq!(stat.size, Some(4096), "the blob itself is known");
        assert_eq!(
            stat.protection,
            ProtectionStatus::NoLocation,
            "a blob with no copy must say it has no location"
        );
    }

    /// BEHAVIOUR 4: a copy whose recorded hash does not match its key is refused.
    ///
    /// NEGATIVE CONTROL: drop the `key_carries_hash` check in `verdict_for`, and this test
    /// fails: the copy is reported `Good` even though its key names another blob.
    #[test]
    fn a_copy_whose_key_does_not_carry_its_hash_is_refused() {
        let mut index = index();
        // The key names blob B while the record claims blob A.
        index.insert_location(copy(HASH_A, "b1", &format!("chunks/{HASH_B}"), Some(NOW)));

        let stat = index.stat_at(HASH_A, NOW);

        assert_eq!(
            stat.locations[0].verdict,
            CopyVerdict::Refused(Refusal::KeyHashMismatch),
            "a key that does not carry the copy's hash must be refused"
        );
        assert_eq!(
            stat.protection,
            ProtectionStatus::Insufficient {
                good_copies: 0,
                required_copies: 2,
                domains_covered: 0,
                required_domains: 2,
            },
            "a refused copy protects nothing"
        );
    }

    /// BEHAVIOUR 5: a policy naming an unknown backend is refused.
    ///
    /// NEGATIVE CONTROL: skip the `known(...)` check in `Policy::bind`, and this test
    /// fails: the policy binds, the index is built, and the unknown backend is carried
    /// silently into every later answer.
    #[test]
    fn a_policy_naming_an_unknown_backend_is_refused() {
        // A cache rule that names a backend that does not exist.
        let mut bad = policy();
        bad.cache_rules.push(CacheRule {
            backend: "nowhere".to_string(),
            ttl_secs: 60,
        });
        let err = bad
            .bind(&[backend("b1"), backend("b2")])
            .expect_err("a policy naming an unknown backend must be refused");
        assert_eq!(
            err,
            PolicyError::UnknownBackend {
                name: "nowhere".to_string()
            },
            "the refusal must name the backend that could not be resolved"
        );
        // And the index refuses to be built over it.
        let err = LocationIndex::ephemeral(vec![backend("b1"), backend("b2")], bad)
            .expect_err("the index must not exist over a policy that cannot be honoured");
        assert!(matches!(err, PolicyError::UnknownBackend { .. }));

        // The same rule for a failure domain: a domain that names a backend that is not
        // there is refused too.
        let mut bad = policy();
        bad.failure_domains[0].backends.push("nowhere".to_string());
        let err = bad
            .bind(&[backend("b1"), backend("b2")])
            .expect_err("a failure domain naming an unknown backend must be refused");
        assert_eq!(
            err,
            PolicyError::UnknownBackend {
                name: "nowhere".to_string()
            }
        );
    }

    // ── the rules around them ──────────────────────────────────────────────────

    /// A key carries its hash in **either house shape** — the wire's `chunks/<hash>` and the
    /// lake's on-disk `chunks/<hash[..2]>/<hash[2..]>` — and in no other shape.
    ///
    /// The on-disk key is built by the repo's own `crate::chunk_path`, so this test cannot
    /// drift away from the layout the lake actually writes and reads back.
    ///
    /// NEGATIVE CONTROL: drop the two-segment rule in `key_carries_hash` (keep only the
    /// last-segment rule), and this test fails: the lake's own on-disk chunk key is
    /// refused, and a legitimate local copy would protect nothing.
    #[test]
    fn a_key_carries_its_hash_in_either_house_shape() {
        // The wire shape: the chunk hash IS the object key.
        assert!(key_carries_hash(&format!("chunks/{HASH_A}"), HASH_A));
        // The on-disk shape, built by the lake's own path function.
        let on_disk = crate::chunk_path(std::path::Path::new(""), HASH_A);
        let on_disk = on_disk.to_string_lossy().to_string();
        assert_eq!(
            on_disk,
            format!("chunks/{}/{}", &HASH_A[..2], &HASH_A[2..]),
            "the lake's on-disk layout is chunks/<hash[..2]>/<hash[2..]>"
        );
        assert!(
            key_carries_hash(&on_disk, HASH_A),
            "the lake's own on-disk chunk path must carry its hash"
        );
        // A key under another blob does not.
        assert!(!key_carries_hash(&format!("chunks/{HASH_B}"), HASH_A));
        // And neither does the on-disk shape with a foreign hash in its last segment.
        assert!(!key_carries_hash(
            &format!("chunks/{}/{}", &HASH_A[..2], &HASH_B[2..]),
            HASH_A
        ));
        assert!(!key_carries_hash(&format!("chunks/{HASH_A}.tmp"), HASH_A));
        assert!(!key_carries_hash("", HASH_A));
        // The rule is about the last segment, so a bare hash carries itself.
        assert!(key_carries_hash(HASH_A, HASH_A));
    }

    /// A copy stored under the lake's **own on-disk chunk path** is a good copy: the key
    /// carries its hash, so the record can be trusted to be a copy of this blob.
    ///
    /// NEGATIVE CONTROL: drop the two-segment rule in `key_carries_hash`, and this test
    /// fails: a legitimate local copy is refused and protects nothing.
    #[test]
    fn a_copy_under_the_lakes_own_on_disk_path_is_good() {
        let mut index = index();
        let key = crate::chunk_path(std::path::Path::new(""), HASH_A)
            .to_string_lossy()
            .to_string();
        index.insert_location(copy(HASH_A, "b1", &key, Some(NOW)));

        let stat = index.stat_at(HASH_A, NOW);
        assert_eq!(
            stat.locations[0].verdict,
            CopyVerdict::Good,
            "the lake's own chunk path names this blob, so the copy is good"
        );
        assert!(matches!(
            stat.protection,
            ProtectionStatus::Insufficient { good_copies: 1, .. }
        ));
    }

    /// A copy that was never verified is not good: we do not know that it is there.
    #[test]
    fn an_unconfirmed_copy_is_not_good() {
        let mut index = index();
        index.insert_location(copy(HASH_A, "b1", &format!("chunks/{HASH_A}"), None));
        let stat = index.stat_at(HASH_A, NOW);
        assert_eq!(stat.locations[0].verdict, CopyVerdict::Unconfirmed);
        assert!(matches!(
            stat.protection,
            ProtectionStatus::Insufficient { good_copies: 0, .. }
        ));
    }

    /// A copy the writer saw missing, or saw corrupt, protects nothing — and says which.
    #[test]
    fn a_missing_or_corrupt_copy_protects_nothing_and_says_which() {
        let mut index = index();
        let mut missing = copy(HASH_A, "b1", &format!("chunks/{HASH_A}"), Some(NOW));
        missing.state = LocationState::Missing;
        index.insert_location(missing);
        let mut corrupt = copy(HASH_A, "b2", &format!("chunks/{HASH_A}"), Some(NOW));
        corrupt.state = LocationState::Corrupt;
        index.insert_location(corrupt);

        let stat = index.stat_at(HASH_A, NOW);
        assert_eq!(stat.locations[0].verdict, CopyVerdict::Missing);
        assert_eq!(stat.locations[1].verdict, CopyVerdict::Corrupt);
        assert!(matches!(
            stat.protection,
            ProtectionStatus::Insufficient { good_copies: 0, .. }
        ));
    }

    /// A copy at a backend the index does not know is refused: nothing can be said
    /// about a store we have never heard of.
    #[test]
    fn a_copy_at_an_unknown_backend_is_refused() {
        let mut index = index();
        index.insert_location(copy(
            HASH_A,
            "nowhere",
            &format!("chunks/{HASH_A}"),
            Some(NOW),
        ));
        let stat = index.stat_at(HASH_A, NOW);
        assert_eq!(
            stat.locations[0].verdict,
            CopyVerdict::Refused(Refusal::UnknownBackend)
        );
        assert!(matches!(
            stat.protection,
            ProtectionStatus::Insufficient { good_copies: 0, .. }
        ));
    }

    /// Two copies in ONE failure domain are one domain's worth of protection: the spread
    /// rule is what "protected" means, not the raw count of copies.
    #[test]
    fn two_copies_in_one_failure_domain_do_not_protect() {
        // b1 and b3 share rack-a.
        let mut policy = policy();
        policy.failure_domains = vec![
            FailureDomain {
                name: "rack-a".to_string(),
                backends: vec!["b1".to_string(), "b3".to_string()],
            },
            FailureDomain {
                name: "rack-b".to_string(),
                backends: vec!["b2".to_string()],
            },
        ];
        let mut index =
            LocationIndex::ephemeral(vec![backend("b1"), backend("b2"), backend("b3")], policy)
                .expect("the policy binds");
        index.insert_blob(Blob {
            hash: HASH_A.to_string(),
            size: 4096,
        });
        index.insert_location(copy(HASH_A, "b1", &format!("chunks/{HASH_A}"), Some(NOW)));
        index.insert_location(copy(HASH_A, "b3", &format!("chunks/{HASH_A}"), Some(NOW)));

        let stat = index.stat_at(HASH_A, NOW);
        assert_eq!(
            stat.protection,
            ProtectionStatus::Insufficient {
                good_copies: 2,
                required_copies: 2,
                domains_covered: 1,
                required_domains: 2,
            },
            "two copies in one rack are one failure domain's worth of protection"
        );
    }

    /// A policy that puts one backend in two failure domains is refused: one copy would
    /// otherwise count as two domains' worth of spread.
    #[test]
    fn a_backend_in_two_failure_domains_is_refused() {
        let mut policy = policy();
        policy.failure_domains[1].backends.push("b1".to_string());
        let err = policy
            .bind(&[backend("b1"), backend("b2")])
            .expect_err("one backend in two domains must be refused");
        assert_eq!(
            err,
            PolicyError::BackendInTwoDomains {
                backend: "b1".to_string(),
                first: "rack-a".to_string(),
                second: "rack-b".to_string(),
            }
        );
    }

    /// A policy that requires no copies at all is refused: it would make every blob
    /// trivially protected.
    #[test]
    fn a_policy_that_requires_no_copies_is_refused() {
        let mut policy = policy();
        policy.required_copies = 0;
        let err = policy
            .bind(&[backend("b1"), backend("b2")])
            .expect_err("a policy with no required copies must be refused");
        assert_eq!(err, PolicyError::NoCopies { required: 0 });
    }

    /// A hash the index has never heard of says so, and does not invent a size.
    #[test]
    fn an_unknown_hash_says_so() {
        let index = index();
        let stat = index.stat_at(HASH_B, NOW);
        assert_eq!(stat.size, None);
        assert!(stat.locations.is_empty());
        assert_eq!(stat.protection, ProtectionStatus::Unknown);
    }

    /// `stat` is read-only: it changes nothing in the index, and it answers the same
    /// thing twice.
    #[test]
    fn stat_does_not_mutate_the_index() {
        let mut index = index();
        index.insert_location(copy(HASH_A, "b1", &format!("chunks/{HASH_A}"), Some(NOW)));
        let before = index.clone();

        let first = index.stat_at(HASH_A, NOW);
        let second = index.stat_at(HASH_A, NOW);

        assert_eq!(first, second, "the same question must get the same answer");
        assert_eq!(index.blobs, before.blobs, "stat must not touch the blobs");
        assert_eq!(
            index.locations, before.locations,
            "stat must not touch the copies"
        );
        assert_eq!(
            index.backends, before.backends,
            "stat must not touch the backends"
        );
    }

    /// Recording a second copy for the same (hash, backend) replaces the first: the index
    /// never holds two conflicting claims about one copy.
    #[test]
    fn a_second_record_for_the_same_copy_replaces_the_first() {
        let mut index = index();
        index.insert_location(copy(HASH_A, "b1", &format!("chunks/{HASH_A}"), Some(NOW)));
        let mut newer = copy(HASH_A, "b1", &format!("chunks/{HASH_A}"), Some(NOW + 10));
        newer.state = LocationState::Corrupt;
        index.insert_location(newer);

        let stat = index.stat_at(HASH_A, NOW + 10);
        assert_eq!(stat.locations.len(), 1, "one copy, one claim");
        assert_eq!(stat.locations[0].verdict, CopyVerdict::Corrupt);
    }

    /// The records carry a wire form in the repo's universal term, and it round-trips.
    #[test]
    fn the_records_round_trip_through_the_universal_term() {
        let blob = Blob {
            hash: HASH_A.to_string(),
            size: 4096,
        };
        assert_eq!(Blob::from_term(&blob.to_term()).expect("blob"), blob);

        let mut location = copy(HASH_A, "b1", &format!("chunks/{HASH_A}"), Some(NOW));
        assert_eq!(
            Location::from_term(&location.to_term()).expect("location"),
            location
        );
        location.last_verified = None;
        assert_eq!(
            Location::from_term(&location.to_term()).expect("location"),
            location,
            "an unconfirmed copy round-trips too"
        );

        let backend = backend("b1");
        assert_eq!(
            Backend::from_term(&backend.to_term()).expect("backend"),
            backend
        );

        let policy = policy();
        assert_eq!(
            Policy::from_term(&policy.to_term()).expect("policy"),
            policy
        );
    }

    /// The fixture hashes really are content hashes (BLAKE3, the function the lake hashes
    /// chunks with) — a fixture that faked one would not test anything.
    #[test]
    fn the_fixture_hashes_are_content_hashes() {
        use wirefold::crypto::{blake3, to_hex};
        assert_eq!(
            HASH_A,
            to_hex(&blake3(b"blob a")),
            "HASH_A is not the content hash"
        );
        assert_eq!(
            HASH_B,
            to_hex(&blake3(b"blob b")),
            "HASH_B is not the content hash"
        );
        assert_eq!(HASH_A.len(), 64, "a BLAKE3-256 digest is 64 hex chars");
    }
}

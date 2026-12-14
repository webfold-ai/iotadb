//! **The store epoch, the audit chain, and rollback handling** — everything `CredentialStore` does
//! about the fact that its own directory can be restored from an older snapshot.
//!
//! * A persisted monotone **epoch** (`u64`) that increments on every security-relevant write: key
//!   revocation, session close, rel write/delete of a monotone relation (and every ordinary rel
//!   delete), account delete/disable/enable, admin overrides, and rollback acknowledgement.
//! * Each increment appends an **event** (`ev:{epoch}` in `meta.kvlog`) holding the new head digest of
//!   a hash chain (`anchor::chain_digest`), the event kind/detail (the audit trail) and the byte length
//!   of every log at that moment.
//! * After every epoch change the head is **published** to the [`HeadAnchor`] (best effort by
//!   default; `AnchorPolicy::FailClosed` refuses further security writes while it cannot be published).
//! * On **open**, the anchor is compared with the store. Anchor ahead of the store means the store was
//!   restored from an older snapshot: refuse, unless the operator passes
//!   `StoreOptions::acknowledge_rollback(anchor_epoch)`, which enters the *platform epoch bump*:
//!   every session, one-time code and access token is deleted, every API key and every account
//!   created before the bump is quarantined until re-issued or explicitly re-attested, and a
//!   `rolled_back_from` record is appended.
//!
//! **Journal first, then act, then record that it was done.** A security-relevant write is three
//! durable steps: (1) the event, written together with a replayable *intent* (`meta.intent`: the exact
//! log operation(s) about to be made) and published to the anchor; (2) the mutation itself; (3) the
//! `meta.applied` record, holding the length of every log AFTER the mutation. The event's own lengths
//! are from BEFORE the mutation, so by themselves they let a restore of just the mutated log to the
//! instant before it pass every check (log not shorter than recorded, metadata and anchor current) and
//! silently undo a successful revocation. Step (3) closes that: the floor a log may not fall below at
//! open is the `applied` lengths of the latest event. A state with the intent but no `applied` record
//! is the crash window (event durable, mutation possibly not) and is also exactly what a crash-consistent
//! snapshot taken in that window contains; it cannot be told apart from a crash and is not a rollback
//! (the anchor is not ahead), so open recovers FORWARD by replaying the intent (idempotent), finishes
//! the follow-up steps and writes `applied`. An intent whose event the anchor never saw (a refused
//! `FailClosed` write, or a crash before the publish) was never acknowledged and is discarded, not replayed.
//!
//! What the anchor can and cannot recover (precisely): it carries only `(epoch, digest)`. It proves
//! THAT the store went backwards and by how many security events; it does not carry WHAT was lost.
//! The restore therefore cannot know which keys were revoked, which accounts deleted/disabled or which
//! `revoked#actor` tuples removed since the snapshot, and the state it holds for those may be stale in
//! the permissive direction. The acknowledged-rollback state closes that gap by *forced re-issuance*:
//! nothing minted before the bump is honoured until re-issued (a new key) or re-attested by an
//! operator (`reattest_key` / `reattest_account`) who has checked it against an independent record.
//! Monotone tuples (`revoked#actor`, `suspended`) removed by the restore are NOT recoverable from the
//! store or the anchor and must be re-applied from the system of record.

use crate::anchor::{chain_digest, digest_from_hex, genesis_digest, HeadAnchor};
use crate::error::{AnchorUnavailable, StoreError};
use crate::kvlog::{Kvlog, Op};
use crate::sha256;
use crate::CredentialStore;
use crate::{hex_of, unhex};
use std::collections::BTreeSet;
use std::fmt;
use std::io;
use std::sync::Arc;

/// `meta` key holding the journaled intent (`{epoch}\t{encoded}`) of the latest mutation until it is
/// recorded as complete.
const INTENT_KEY: &str = "intent";
/// `meta` key holding `{epoch}\t{lens}`: the log lengths after the latest event's mutation.
const APPLIED_KEY: &str = "applied";

/// What to do when the new head cannot be published to the anchor after a security-relevant write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AnchorPolicy {
    /// The write succeeds; `anchor_stale()` is raised and the next successful publish clears it.
    #[default]
    BestEffort,
    /// The head is published BEFORE the change is made durable; if it cannot be, the call returns an
    /// [`AnchorUnavailable`] error and the change is NOT applied, and every further security-relevant
    /// write is refused until [`CredentialStore::retry_anchor`] (or the next attempt) succeeds. Reads
    /// and verification keep working. The price: while the anchor is down nothing can be revoked,
    /// deleted or disabled — choose `BestEffort` if revoking during an anchor outage matters more.
    FailClosed,
}

/// How to open a store. `StoreOptions::default()` is the strict historical behaviour: refuse corrupt
/// or torn logs, hold the single-writer lock, no anchor.
#[derive(Clone)]
pub struct StoreOptions {
    /// Truncate a torn final record per log (never mid-file corruption); see `Kvlog::open_repairing`.
    pub repair: bool,
    /// The external head anchor (should live on separate storage).
    pub anchor: Option<Arc<dyn HeadAnchor>>,
    pub anchor_policy: AnchorPolicy,
    /// Continue after a detected rollback; must equal the epoch the refusal message names.
    pub acknowledge_rollback: Option<u64>,
    /// Adopt an empty anchor for a store that is already past epoch 0 (first deployment of an anchor).
    pub initialize_anchor: bool,
    /// Extra relation / object-type names that only move forward (added to `revoked`, `suspended`).
    pub monotone_relations: BTreeSet<String>,
    /// Proceed (without the single-writer lock) on a platform that cannot lock at all. Off by default.
    pub allow_unlocked: bool,
}

impl Default for StoreOptions {
    fn default() -> Self {
        Self {
            repair: false,
            anchor: None,
            anchor_policy: AnchorPolicy::BestEffort,
            acknowledge_rollback: None,
            initialize_anchor: false,
            monotone_relations: crate::rel::DEFAULT_MONOTONE
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            allow_unlocked: false,
        }
    }
}

impl fmt::Debug for StoreOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreOptions")
            .field("repair", &self.repair)
            .field("anchor", &self.anchor.as_ref().map(|_| "<anchor>"))
            .field("anchor_policy", &self.anchor_policy)
            .field("acknowledge_rollback", &self.acknowledge_rollback)
            .field("initialize_anchor", &self.initialize_anchor)
            .field("monotone_relations", &self.monotone_relations)
            .field("allow_unlocked", &self.allow_unlocked)
            .finish()
    }
}

impl StoreOptions {
    /// Allow truncating a torn final record (explicit repair path).
    #[must_use]
    pub fn repairing(mut self) -> Self {
        self.repair = true;
        self
    }
    /// Publish the head to, and check rollback against, `anchor`.
    #[must_use]
    pub fn with_anchor(mut self, anchor: Arc<dyn HeadAnchor>) -> Self {
        self.anchor = Some(anchor);
        self
    }
    #[must_use]
    pub fn with_anchor_policy(mut self, policy: AnchorPolicy) -> Self {
        self.anchor_policy = policy;
        self
    }
    /// Acknowledge a detected rollback: `anchor_epoch` must be the epoch the refusal reported.
    #[must_use]
    pub fn acknowledge_rollback(mut self, anchor_epoch: u64) -> Self {
        self.acknowledge_rollback = Some(anchor_epoch);
        self
    }
    /// Adopt a blank anchor for an already-populated store (one time, when introducing an anchor).
    #[must_use]
    pub fn initialize_anchor(mut self) -> Self {
        self.initialize_anchor = true;
        self
    }
    /// Add names to the monotone set (the defaults `revoked`/`suspended` always stay).
    #[must_use]
    pub fn with_monotone_relations<I: IntoIterator<Item = S>, S: Into<String>>(
        mut self,
        names: I,
    ) -> Self {
        self.monotone_relations
            .extend(names.into_iter().map(Into::into));
        self
    }
}

/// An explicitly named administrator performing an override. Both fields are required and are written
/// into the audit chain.
#[derive(Debug, Clone)]
pub struct AdminAction {
    pub actor: String,
    pub reason: String,
}

impl AdminAction {
    #[must_use]
    pub fn new(actor: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            actor: actor.into(),
            reason: reason.into(),
        }
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        if self.actor.trim().is_empty() || self.reason.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an admin override needs a named actor and a reason (both are audited)",
            ));
        }
        Ok(())
    }

    pub(crate) fn detail(&self) -> String {
        format!("by={} reason={}", self.actor, self.reason)
    }
}

/// A snapshot of the anchor gauges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnchorStatus {
    pub configured: bool,
    pub store_epoch: u64,
    /// The epoch most recently published successfully (this process lifetime or confirmed at open).
    pub anchored_epoch: Option<u64>,
    /// A publish failed and the anchor is behind the store. The `anchor_stale` gauge.
    pub stale: bool,
    /// `store_epoch - anchored_epoch` while stale.
    pub lag: u64,
    pub last_error: Option<String>,
    pub policy: AnchorPolicy,
}

/// One entry of the audit chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEvent {
    pub epoch: u64,
    pub kind: String,
    pub detail: String,
    /// The chain head after this event, hex.
    pub head: String,
}

/// In-memory mirror of the persisted epoch metadata plus anchor bookkeeping.
pub(crate) struct EpochState {
    pub id: String,
    pub epoch: u64,
    pub head: [u8; 32],
    /// Platform generation: bumped by an acknowledged rollback. Keys/accounts minted at a lower
    /// generation are quarantined.
    pub gen: u64,
    pub anchor: Option<Arc<dyn HeadAnchor>>,
    pub policy: AnchorPolicy,
    pub anchored_epoch: Option<u64>,
    pub stale: bool,
    pub last_error: Option<String>,
    pub monotone: BTreeSet<String>,
}

/// `ev:{epoch:020}` → `{head}\t{lens}\t{gen}\t{kind}\t{detail}`.
struct ParsedEvent<'a> {
    head: [u8; 32],
    lens: &'a str,
    gen: u64,
    kind: &'a str,
    detail: &'a str,
}

fn parse_event(v: &str) -> Option<ParsedEvent<'_>> {
    let mut f = v.splitn(5, '\t');
    Some(ParsedEvent {
        head: digest_from_hex(f.next()?)?,
        lens: f.next()?,
        gen: f.next()?.parse().ok()?,
        kind: f.next()?,
        detail: f.next().unwrap_or(""),
    })
}

/// Which of the store's logs an [`Intent`] writes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LogId {
    Keys,
    Rel,
    Sessions,
    Accounts,
}

impl LogId {
    fn name(self) -> &'static str {
        match self {
            LogId::Keys => "keys",
            LogId::Rel => "rel",
            LogId::Sessions => "sessions",
            LogId::Accounts => "accounts",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "keys" => LogId::Keys,
            "rel" => LogId::Rel,
            "sessions" => LogId::Sessions,
            "accounts" => LogId::Accounts,
            _ => return None,
        })
    }
}

/// The replayable description of a security mutation, persisted in the same write as its event.
/// Replaying is idempotent: an operation whose effect already holds is skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Intent {
    /// Plain key operations on one log: `Some(v)` = set, `None` = delete.
    Ops(LogId, Vec<(String, Option<String>)>),
    /// Add / remove one subject in a relation tuple's member list (by tuple key).
    RelAdd {
        key: String,
        subject: String,
    },
    RelRemove {
        key: String,
        subject: String,
    },
}

impl Intent {
    pub(crate) fn set(log: LogId, key: impl Into<String>, value: impl Into<String>) -> Self {
        Intent::Ops(log, vec![(key.into(), Some(value.into()))])
    }

    pub(crate) fn del(log: LogId, keys: impl IntoIterator<Item = String>) -> Self {
        Intent::Ops(log, keys.into_iter().map(|k| (k, None)).collect())
    }

    fn encode(&self) -> String {
        match self {
            Intent::Ops(log, ops) => {
                let ops: Vec<String> = ops
                    .iter()
                    .map(|(k, v)| match v {
                        Some(v) => format!("S:{}:{}", hex_of(k), hex_of(v)),
                        None => format!("D:{}", hex_of(k)),
                    })
                    .collect();
                format!("ops\t{}\t{}", log.name(), ops.join(","))
            }
            Intent::RelAdd { key, subject } => {
                format!("rel+\t{}\t{}", hex_of(key), hex_of(subject))
            }
            Intent::RelRemove { key, subject } => {
                format!("rel-\t{}\t{}", hex_of(key), hex_of(subject))
            }
        }
    }

    fn decode(s: &str) -> Option<Self> {
        let mut f = s.splitn(3, '\t');
        let (kind, a, b) = (f.next()?, f.next()?, f.next()?);
        Some(match kind {
            "ops" => {
                let mut ops = Vec::new();
                for part in b.split(',').filter(|p| !p.is_empty()) {
                    let mut p = part.split(':');
                    match p.next()? {
                        "S" => ops.push((unhex(p.next()?)?, Some(unhex(p.next()?)?))),
                        "D" => ops.push((unhex(p.next()?)?, None)),
                        _ => return None,
                    }
                }
                Intent::Ops(LogId::parse(a)?, ops)
            }
            "rel+" => Intent::RelAdd {
                key: unhex(a)?,
                subject: unhex(b)?,
            },
            "rel-" => Intent::RelRemove {
                key: unhex(a)?,
                subject: unhex(b)?,
            },
            _ => return None,
        })
    }
}

impl EpochState {
    /// Load (and, for a brand-new directory, initialise) the epoch metadata.
    pub(crate) fn load(meta: &mut Kvlog, opts: &StoreOptions) -> Result<Self, StoreError> {
        let id = match meta.get("id") {
            Some(i) => i.to_string(),
            None => {
                let i = crate::urandom_hex(16)?;
                meta.set("id", &i)?;
                i
            }
        };
        // The whole position (epoch, chain head, platform generation) is read from the LAST committed
        // event record: one record per event, appended in one write, so a torn append can only lose
        // the entire event — never leave an epoch that disagrees with its head.
        let (epoch, head, gen) = match meta.last_with_prefix("ev:") {
            None => (0, genesis_digest(&id), 0),
            Some((k, v)) => {
                let corrupt = || StoreError::MetaCorrupt { key: k.clone() };
                let epoch: u64 = k
                    .strip_prefix("ev:")
                    .and_then(|n| n.parse().ok())
                    .ok_or_else(corrupt)?;
                let ev = parse_event(v).ok_or_else(corrupt)?;
                (epoch, ev.head, ev.gen)
            }
        };
        Ok(Self {
            id,
            epoch,
            head,
            gen,
            anchor: opts.anchor.clone(),
            policy: opts.anchor_policy,
            anchored_epoch: None,
            stale: false,
            last_error: None,
            monotone: opts.monotone_relations.clone(),
        })
    }
}

/// Collapse anything that could break the one-line record framing or smuggle structure.
fn clean(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(512)
        .collect()
}

impl CredentialStore {
    /// The store's monotone security epoch: increments on every security-relevant write and never goes
    /// down. Stamped into key- and session-verification results.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.st.epoch
    }

    /// The platform generation (number of acknowledged rollbacks). Keys and accounts minted at an
    /// earlier generation are quarantined.
    #[must_use]
    pub fn platform_generation(&self) -> u64 {
        self.st.gen
    }

    /// The store's random identity (minted at first creation, preserved by snapshots).
    #[must_use]
    pub fn store_id(&self) -> &str {
        &self.st.id
    }

    /// The current head digest of the audit chain.
    #[must_use]
    pub fn head_digest(&self) -> [u8; 32] {
        self.st.head
    }

    /// The `anchor_stale` gauge: a publish failed and the anchor is behind the store.
    #[must_use]
    pub fn anchor_stale(&self) -> bool {
        self.st.stale
    }

    /// All anchor gauges at once.
    #[must_use]
    pub fn anchor_status(&self) -> AnchorStatus {
        AnchorStatus {
            configured: self.st.anchor.is_some(),
            store_epoch: self.st.epoch,
            anchored_epoch: self.st.anchored_epoch,
            stale: self.st.stale,
            lag: if self.st.stale {
                self.st.epoch - self.st.anchored_epoch.unwrap_or(0).min(self.st.epoch)
            } else {
                0
            },
            last_error: self.st.last_error.clone(),
            policy: self.st.policy,
        }
    }

    /// Torn tails dropped while opening with `StoreOptions::repairing()`.
    #[must_use]
    pub fn repairs(&self) -> &[crate::kvlog::RepairReport] {
        &self.repairs
    }

    /// Permission tightenings applied when opening (an upgraded deployment's `0644` logs and `0755`
    /// directory become `0600`/`0700`). Empty when nothing needed changing.
    #[must_use]
    pub fn permission_fixes(&self) -> &[crate::kvlog::PermFix] {
        &self.perm_fixes
    }

    /// The audit chain, oldest first (`ev:` records in `meta.kvlog`).
    #[must_use]
    pub fn audit_log(&self) -> Vec<AuditEvent> {
        let mut out: Vec<AuditEvent> = self
            .meta
            .iter()
            .filter_map(|(k, v)| {
                let epoch: u64 = k.strip_prefix("ev:")?.parse().ok()?;
                let ev = parse_event(v)?;
                Some(AuditEvent {
                    epoch,
                    kind: ev.kind.to_string(),
                    detail: ev.detail.to_string(),
                    head: sha256::hex(&ev.head),
                })
            })
            .collect();
        out.sort_by_key(|e| e.epoch);
        out
    }

    /// Try again to publish the current head (clears `anchor_stale` on success).
    ///
    /// # Errors
    /// The anchor's error.
    pub fn retry_anchor(&mut self) -> io::Result<()> {
        self.publish_head()
    }

    pub(crate) fn publish_head(&mut self) -> io::Result<()> {
        let Some(a) = self.st.anchor.clone() else {
            return Ok(());
        };
        match a.publish(self.st.epoch, self.st.head) {
            Ok(()) => {
                self.st.anchored_epoch = Some(self.st.epoch);
                self.st.stale = false;
                self.st.last_error = None;
                Ok(())
            }
            Err(e) => {
                self.st.stale = true;
                self.st.last_error = Some(e.to_string());
                Err(e)
            }
        }
    }

    /// Call at the start of every security-relevant write: under `FailClosed`, refuse while the anchor
    /// is behind (after one attempt to catch it up).
    pub(crate) fn guard_security_write(&mut self) -> io::Result<()> {
        if self.st.policy == AnchorPolicy::FailClosed && self.st.stale {
            if let Err(e) = self.publish_head() {
                return Err(io::Error::other(AnchorUnavailable {
                    epoch: self.st.epoch,
                    reason: e.to_string(),
                }));
            }
        }
        Ok(())
    }

    /// `kind=len` of every log the lens string covers, in a fixed order.
    fn lens_pairs(&self) -> [(&'static str, u64); 7] {
        [
            ("keys", self.keys.len()),
            ("rel", self.rel.len()),
            ("rl", self.rl.len()),
            ("sec", self.sec.len()),
            ("lease", self.lease.len()),
            ("accounts", self.accounts.len()),
            ("sessions", self.sessions.len()),
        ]
    }

    fn lens_string(&self) -> String {
        self.lens_pairs()
            .iter()
            .map(|(n, l)| format!("{n}:{l}"))
            .collect::<Vec<_>>()
            .join(",")
    }

    /// Append one epoch event. The event is ONE record (`ev:{epoch}`) holding the new chain head, the
    /// log lengths, the platform generation, and the audit kind/detail, so it is its own commit point:
    /// a torn append drops the whole event and the store is simply at the previous epoch. `extra`
    /// records (idempotent flags, informational) are written in the same write but BEFORE it; if the
    /// event is lost they are harmless leftovers.
    fn commit_event(
        &mut self,
        new_epoch: u64,
        new_gen: u64,
        kind: &str,
        detail: &str,
        extra: &[(String, String)],
    ) -> io::Result<()> {
        let detail = clean(detail);
        let lens = self.lens_string();
        let head = chain_digest(&self.st.head, new_epoch, kind, &detail, &lens);
        let head_hex = sha256::hex(&head);
        let ev_key = format!("ev:{new_epoch:020}");
        let ev_val = format!("{head_hex}\t{lens}\t{new_gen}\t{kind}\t{detail}");
        let mut ops: Vec<Op<'_>> = Vec::new();
        for (k, v) in extra {
            ops.push(Op::Set(k, v));
        }
        ops.push(Op::Set(&ev_key, &ev_val));
        self.meta.apply(&ops)?;
        self.st.epoch = new_epoch;
        self.st.head = head;
        self.st.gen = new_gen;
        Ok(())
    }

    /// Record a security-relevant event: bump the epoch, extend the chain, publish the head. Call
    /// BEFORE making the change itself durable (journal first, then act): the change can then only
    /// ever be durable if its event — and, once this returns `Ok`, the anchor — already is, so a crash
    /// between the two leaves an epoch with nothing behind it (harmless), never a change with no epoch
    /// behind it (which a restore of an older snapshot could silently undo). Under
    /// `AnchorPolicy::FailClosed` an unpublishable head returns `Err` and the caller must NOT make the
    /// change. Returns the new epoch. Pair with [`Self::complete_mutation`] once the change is durable.
    pub(crate) fn security_event(&mut self, kind: &str, detail: &str) -> io::Result<u64> {
        self.security_event_with(kind, detail, &[])
    }

    /// [`Self::security_event`] for a mutation that can be replayed: `intent` is journaled in the same
    /// write as the event and then applied here. The caller runs any follow-up steps (which must
    /// themselves be resumable from durable markers) and then calls [`Self::complete_mutation`].
    pub(crate) fn security_mutation(
        &mut self,
        kind: &str,
        detail: &str,
        intent: &Intent,
    ) -> io::Result<u64> {
        let next = self
            .st
            .epoch
            .checked_add(1)
            .ok_or_else(|| io::Error::other("epoch overflow"))?;
        let rec = (
            INTENT_KEY.to_string(),
            format!("{next}\t{}", intent.encode()),
        );
        let n = self.security_event_with(kind, detail, &[rec])?;
        self.apply_intent(intent)?;
        Ok(n)
    }

    fn security_event_with(
        &mut self,
        kind: &str,
        detail: &str,
        extra: &[(String, String)],
    ) -> io::Result<u64> {
        let next = self
            .st
            .epoch
            .checked_add(1)
            .ok_or_else(|| io::Error::other("epoch overflow"))?;
        self.commit_event(next, self.st.gen, kind, detail, extra)?;
        if let Err(e) = self.publish_head() {
            if self.st.policy == AnchorPolicy::FailClosed {
                // Refused, hence never acknowledged: it must not be replayed at the next open.
                if !extra.is_empty() {
                    let _ = self.meta.del(INTENT_KEY);
                }
                return Err(io::Error::other(AnchorUnavailable {
                    epoch: self.st.epoch,
                    reason: e.to_string(),
                }));
            }
        }
        Ok(self.st.epoch)
    }

    /// Make one journaled operation durable. Idempotent: an operation whose effect already holds is
    /// skipped (the replay of an intent whose mutation did land is a no-op).
    pub(crate) fn apply_intent(&mut self, intent: &Intent) -> io::Result<()> {
        match intent {
            Intent::Ops(log, ops) => {
                let l = self.log_mut(*log);
                let todo: Vec<Op<'_>> = ops
                    .iter()
                    .filter(|(k, v)| match v {
                        Some(v) => l.get(k) != Some(v.as_str()),
                        None => l.get(k).is_some(),
                    })
                    .map(|(k, v)| match v {
                        Some(v) => Op::Set(k, v),
                        None => Op::Del(k),
                    })
                    .collect();
                l.apply(&todo)
            }
            Intent::RelAdd { key, subject } => {
                let cur = self.rel.get(key).unwrap_or("").to_string();
                let new = crate::rel::add_subject(&cur, subject);
                if new == cur {
                    return Ok(());
                }
                self.rel.set(key, &new)
            }
            Intent::RelRemove { key, subject } => {
                let Some(cur) = self.rel.get(key).map(str::to_string) else {
                    return Ok(());
                };
                match crate::rel::remove_subject(&cur, subject) {
                    Some(rest) if rest == cur => Ok(()),
                    Some(rest) => self.rel.set(key, &rest),
                    None => self.rel.del(key),
                }
            }
        }
    }

    fn log_mut(&mut self, l: LogId) -> &mut Kvlog {
        match l {
            LogId::Keys => &mut self.keys,
            LogId::Rel => &mut self.rel,
            LogId::Sessions => &mut self.sessions,
            LogId::Accounts => &mut self.accounts,
        }
    }

    /// Record that the mutation of event `epoch` is durable (every follow-up step done): writes the
    /// lengths of all logs AFTER it as the new floor for the open-time regression check, and retires
    /// the intent. Without this record the latest event's lengths are from before its mutation, and a
    /// restore of just the mutated log to that instant would pass every check.
    pub(crate) fn complete_mutation(&mut self, epoch: u64) -> io::Result<()> {
        if epoch != self.st.epoch {
            return Ok(()); // superseded by a later event, which carries its own floor
        }
        let rec = format!("{epoch}\t{}", self.lens_string());
        let mut ops = vec![Op::Set(APPLIED_KEY, rec.as_str())];
        if self.meta.get(INTENT_KEY).is_some() {
            ops.push(Op::Del(INTENT_KEY));
        }
        self.meta.apply(&ops)
    }

    /// The pending intent of the CURRENT epoch, if its mutation was not recorded as complete.
    fn pending_intent(&self) -> Option<Result<Intent, ()>> {
        let (e, spec) = self.meta.get(INTENT_KEY)?.split_once('\t')?;
        (e.parse::<u64>().ok()? == self.st.epoch).then(|| Intent::decode(spec).ok_or(()))
    }

    /// Open-time, BEFORE [`Self::reconcile`]: has the anchor seen the pending intent's event? If not
    /// (a `FailClosed` refusal, or a crash before the publish) the caller was never told it succeeded
    /// and the intent is discarded instead of replayed.
    pub(crate) fn intent_was_anchored(&self) -> Result<bool, StoreError> {
        match &self.st.anchor {
            None => Ok(true),
            Some(a) => Ok(match a.latest().map_err(StoreError::AnchorUnreadable)? {
                Some((ae, _)) => ae >= self.st.epoch,
                None => true,
            }),
        }
    }

    /// Open-time, AFTER [`Self::reconcile`]: replay the latest event's journaled mutation if it was
    /// not recorded as complete — the crash window, and equally a crash-consistent snapshot taken in
    /// it. Idempotent; a stale intent (an older epoch) is dropped.
    pub(crate) fn replay_pending_intent(&mut self, anchored: bool) -> io::Result<()> {
        if self.meta.get(INTENT_KEY).is_none() {
            return Ok(());
        }
        match self.pending_intent() {
            Some(Ok(intent)) if anchored => self.apply_intent(&intent),
            Some(Err(())) => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "meta.kvlog: the pending mutation intent is unreadable",
            )),
            _ => self.meta.del(INTENT_KEY),
        }
    }

    /// Open-time, after the follow-up resumptions: record the replayed mutation as complete.
    pub(crate) fn finish_pending_mutation(&mut self) -> io::Result<()> {
        if self.pending_intent().is_some() {
            self.complete_mutation(self.st.epoch)?;
        }
        Ok(())
    }

    /// The chain head recorded at `epoch`.
    fn head_at(&self, epoch: u64) -> Option<[u8; 32]> {
        if epoch == 0 {
            return Some(genesis_digest(&self.st.id));
        }
        let v = self.meta.get(&format!("ev:{epoch:020}"))?;
        digest_from_hex(v.split('\t').next()?)
    }

    /// Did a committed `rolled_back_from` event adopt exactly this anchor head? (After an acknowledged
    /// rollback the store's own history has a gap up to the anchor's epoch; if the process died
    /// before publishing the new head, the anchor still holds the adopted one.)
    fn adopted_anchor(&self, epoch: u64, digest: [u8; 32]) -> bool {
        let want = format!("anchor_epoch={epoch} ");
        let hex = format!("anchor_digest={}", sha256::hex(&digest));
        self.meta.iter().any(|(k, v)| {
            k.starts_with("ev:")
                && parse_event(v).is_some_and(|e| {
                    e.kind == "rolled_back_from"
                        && e.detail.contains(&want)
                        && e.detail.contains(&hex)
                })
        })
    }

    /// Is any log shorter than the store itself recorded at its last security event?
    fn lens_regression(&self) -> Option<(String, u64, u64)> {
        if self.st.epoch == 0 {
            return None;
        }
        let rec = self.meta.get(&format!("ev:{:020}", self.st.epoch))?;
        let mut lens = parse_event(rec)?.lens;
        // Once the latest event's mutation is recorded as complete, the lengths AFTER it are the floor
        // (the event's own are from before it).
        if let Some((e, after)) = self.meta.get(APPLIED_KEY).and_then(|v| v.split_once('\t')) {
            if e.parse::<u64>().ok() == Some(self.st.epoch) {
                lens = after;
            }
        }
        let actual = self.lens_pairs();
        for part in lens.split(',') {
            let (name, n) = part.split_once(':')?;
            let recorded: u64 = n.parse().ok()?;
            if let Some((_, a)) = actual.iter().find(|(an, _)| *an == name) {
                if *a < recorded {
                    return Some((name.to_string(), recorded, *a));
                }
            }
        }
        None
    }

    /// Open-time comparison of the store with the external anchor (and with itself). Either returns
    /// `Ok` with the store consistent, or refuses.
    pub(crate) fn reconcile(&mut self, opts: &StoreOptions) -> Result<(), StoreError> {
        let latest = match &self.st.anchor {
            Some(a) => a.latest().map_err(StoreError::AnchorUnreadable)?,
            None => None,
        };
        let regression = self.lens_regression();
        let store_epoch = self.st.epoch;
        let rolled_back = matches!(latest, Some((ae, _)) if ae > store_epoch);

        if rolled_back || regression.is_some() {
            let anchor_epoch = latest.map(|(ae, _)| ae);
            let required = anchor_epoch.unwrap_or(0).max(store_epoch);
            match opts.acknowledge_rollback {
                Some(x) if x == required => {
                    return self.enter_platform_bump(required, latest, regression);
                }
                Some(given) => return Err(StoreError::RollbackAckMismatch { given, required }),
                None => {
                    return Err(match (rolled_back, regression) {
                        (true, _) => StoreError::RollbackDetected {
                            anchor_epoch: required,
                            store_epoch,
                        },
                        (false, Some((log, recorded, actual))) => StoreError::LogRegression {
                            log,
                            recorded,
                            actual,
                            acknowledge_with: required,
                        },
                        (false, None) => StoreError::RollbackDetected {
                            anchor_epoch: required,
                            store_epoch,
                        },
                    });
                }
            }
        }

        if self.st.anchor.is_none() {
            return Ok(());
        }
        match latest {
            None => {
                if store_epoch > 0 && !opts.initialize_anchor {
                    return Err(StoreError::AnchorMissing { store_epoch });
                }
                // First publish for this anchor. A failure here is the stale gauge, not a refusal.
                let _ = self.publish_head();
            }
            Some((ae, digest)) if ae == store_epoch => {
                if digest != self.st.head {
                    return Err(StoreError::AnchorDiverged { epoch: ae });
                }
                self.st.anchored_epoch = Some(ae);
            }
            Some((ae, digest)) => {
                // The anchor is behind (a publish failed earlier): its head must be part of OUR history.
                if self.head_at(ae) != Some(digest) && !self.adopted_anchor(ae, digest) {
                    return Err(StoreError::AnchorDiverged { epoch: ae });
                }
                self.st.anchored_epoch = Some(ae);
                self.st.stale = true;
                let _ = self.publish_head();
            }
        }
        Ok(())
    }

    /// The platform epoch bump: jump the epoch past everything the anchor has seen, raise the platform
    /// generation (quarantining all earlier keys and accounts), schedule the deletion of every session,
    /// one-time code and access token, and append the `rolled_back_from` record.
    fn enter_platform_bump(
        &mut self,
        required: u64,
        anchor: Option<(u64, [u8; 32])>,
        regression: Option<(String, u64, u64)>,
    ) -> Result<(), StoreError> {
        let new_epoch = required
            .checked_add(1)
            .ok_or_else(|| StoreError::MetaCorrupt {
                key: "epoch".into(),
            })?;
        let new_gen = self
            .st
            .gen
            .checked_add(1)
            .ok_or_else(|| StoreError::MetaCorrupt { key: "gen".into() })?;
        let (ae, ad) = match anchor {
            Some((e, d)) => (e.to_string(), sha256::hex(&d)),
            None => ("-".to_string(), "-".to_string()),
        };
        let detail = format!(
            "anchor_epoch={ae} store_epoch={} anchor_digest={ad}{}",
            self.st.epoch,
            regression
                .map(|(l, r, a)| format!(" log_regression={l}:{r}->{a}"))
                .unwrap_or_default()
        );
        let extra = vec![
            ("pending_invalidate".to_string(), "1".to_string()),
            (
                format!("rolled_back_from:{new_epoch:020}"),
                format!("{ae}|{}|{ad}", self.st.epoch),
            ),
        ];
        self.commit_event(new_epoch, new_gen, "rolled_back_from", &detail, &extra)?;
        self.resume_pending_invalidation()?;
        // Publishing is best effort here as everywhere; a failure raises the stale gauge.
        if let Err(e) = self.publish_head() {
            if self.st.policy == AnchorPolicy::FailClosed {
                return Err(StoreError::Io(io::Error::other(AnchorUnavailable {
                    epoch: self.st.epoch,
                    reason: e.to_string(),
                })));
            }
        }
        Ok(())
    }

    /// Finish a scheduled mass invalidation (idempotent; also run at every open so a crash between
    /// the bump and the wipe cannot leave sessions alive).
    pub(crate) fn resume_pending_invalidation(&mut self) -> io::Result<()> {
        if self.meta.get("pending_invalidate") != Some("1") {
            return Ok(());
        }
        let keys: Vec<String> = self.sessions.keys().cloned().collect();
        let ops: Vec<Op<'_>> = keys.iter().map(|k| Op::Del(k)).collect();
        self.sessions.apply(&ops)?;
        self.meta.set("pending_invalidate", "0")
    }
}

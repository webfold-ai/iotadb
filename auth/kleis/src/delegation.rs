//! **RFC 8693 delegation-chain revocation** — the AIM pattern, backed by kleis's own [`crate::rel`]
//! engine. (feature `delegation`)
//!
//! `aim-core` supplies the wire-format types ([`ActChain`]/[`Claims`]/[`Realm`]) — a separate,
//! independently deployable crate any OIDC/token provider could depend on, not fused into kleis.
//! What kleis adds is the *storage*: revocation is a monotone rel-tuple write (`revoked#actor @
//! {principal_id}`, tenant-scoped, the same NB Set face — presence, not count — every other
//! revocation in this crate uses, `CredentialStore::revoke` included), and validity is a walk of
//! the chain checking each actor against it. This is "enforced at verify_token": a caller decodes
//! the JWT into `aim_core::Claims`, then calls [`chain_is_valid`] before trusting `claims.act`.
//!
//! Per RFC 8693 §4.1.5/§4.1.6, only the *current* (outermost) actor is meant to drive policy
//! decisions — but a chain is a trust delegation: if any actor in it was revoked (compromised,
//! offboarded, whatever), a token minted while they still held that trust must not keep working
//! silently. So [`chain_is_valid`] checks every actor, not just the current one — the conservative
//! reading, matching "revocation is monotone" (once any link is cut, the chain is broken).

pub use aim_core::{ActChain, Claims, DelegationStep, MayAct, Realm, MAX_TOKEN_TTL_SECONDS};

use crate::kvlog::Kvlog;
use crate::rel;

/// Revoke a principal within `tenant` — a monotone rel-tuple write (`revoked#actor @
/// {principal_id}`). Idempotent, like every other revocation in this crate: revoking twice is the
/// same as once, and there is no "un-revoke" (the NB Set face's `write`, never `delete` here).
///
/// # Errors
/// Any `Kvlog` I/O failure.
pub fn revoke_actor(rel_log: &mut Kvlog, tenant: &str, principal_id: &str) -> std::io::Result<()> {
    rel::write(rel_log, tenant, "revoked", "actor", principal_id)
}

/// Whether `principal_id` has been revoked within `tenant` — a single [`rel::check`].
#[must_use]
pub fn is_actor_revoked(rel_log: &Kvlog, tenant: &str, principal_id: &str) -> bool {
    rel::check(rel_log, tenant, "revoked", "actor", principal_id)
}

/// **The chain-validity check** — `false` iff any actor in the chain, current or delegated-from,
/// has been revoked within `tenant`. Call this before trusting a decoded token's `act` chain (the
/// "enforced at verify_token" step).
#[must_use]
pub fn chain_is_valid(rel_log: &Kvlog, tenant: &str, chain: &ActChain) -> bool {
    chain
        .walk()
        .all(|(sub, _iss)| !is_actor_revoked(rel_log, tenant, sub))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(format!("deleg_{name}"));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn fresh_chain_is_valid() {
        let dir = scratch("fresh");
        let rel_log = Kvlog::open(&dir, "rel").unwrap();
        let chain = ActChain::leaf("agent-a").push_actor("agent-b", None);
        assert!(chain_is_valid(&rel_log, "acme", &chain));
    }

    #[test]
    fn revoking_the_current_actor_invalidates_the_chain() {
        let dir = scratch("current");
        let mut rel_log = Kvlog::open(&dir, "rel").unwrap();
        let chain = ActChain::leaf("agent-a").push_actor("agent-b", None);
        assert!(chain_is_valid(&rel_log, "acme", &chain));
        revoke_actor(&mut rel_log, "acme", "agent-b").unwrap();
        assert!(
            !chain_is_valid(&rel_log, "acme", &chain),
            "current actor revoked -> chain invalid"
        );
    }

    #[test]
    fn revoking_a_delegated_from_actor_also_invalidates_the_chain() {
        let dir = scratch("root");
        let mut rel_log = Kvlog::open(&dir, "rel").unwrap();
        let chain = ActChain::leaf("agent-a").push_actor("agent-b", None);
        // agent-a is the ROOT (delegated-from), not the current actor — still must break the chain.
        revoke_actor(&mut rel_log, "acme", "agent-a").unwrap();
        assert!(
            !chain_is_valid(&rel_log, "acme", &chain),
            "root actor revoked -> chain invalid too"
        );
    }

    #[test]
    fn revoking_an_unrelated_actor_does_not_affect_the_chain() {
        let dir = scratch("unrelated");
        let mut rel_log = Kvlog::open(&dir, "rel").unwrap();
        let chain = ActChain::leaf("agent-a").push_actor("agent-b", None);
        revoke_actor(&mut rel_log, "acme", "agent-c").unwrap();
        assert!(chain_is_valid(&rel_log, "acme", &chain));
    }

    #[test]
    fn revocation_is_tenant_scoped() {
        let dir = scratch("tenant");
        let mut rel_log = Kvlog::open(&dir, "rel").unwrap();
        revoke_actor(&mut rel_log, "tenant_a", "agent-x").unwrap();
        assert!(is_actor_revoked(&rel_log, "tenant_a", "agent-x"));
        assert!(
            !is_actor_revoked(&rel_log, "tenant_b", "agent-x"),
            "revocation in tenant_a must not leak into tenant_b"
        );
    }

    #[test]
    fn revoke_is_idempotent_and_survives_restart() {
        let dir = scratch("idem_restart");
        {
            let mut rel_log = Kvlog::open(&dir, "rel").unwrap();
            revoke_actor(&mut rel_log, "acme", "agent-x").unwrap();
            revoke_actor(&mut rel_log, "acme", "agent-x").unwrap(); // idempotent
        }
        let rel_log2 = Kvlog::open(&dir, "rel").unwrap();
        assert!(
            is_actor_revoked(&rel_log2, "acme", "agent-x"),
            "revocation persists across restart"
        );
    }
}

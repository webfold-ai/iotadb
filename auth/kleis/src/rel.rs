//! **The authzed/SpiceDB/Zanzibar face** — direct port of `proof/Runtime/Iotadb.lean §5`. A relation
//! tuple is `object#relation @ subject`; `subject` is either a leaf (`"user:alice"`) or a userset
//! reference to another tuple (`"group:eng#member"`). `check` is not a separate engine — it is
//! [`reach`], the transitive collapse (the same fixpoint-over-a-frontier the proof's `reach` is),
//! expanding through userset-shaped members until the subject is found or nothing new is reachable.
//!
//! **Namespacing is the tenant coordinate.** The proof's CLI takes `<ns>` as the collection scope
//! (`iotadb rel write <db> <ns> <object> <relation> <subject>` → the tuple lives at `{ns}.rel`); here
//! it's folded into the key (`{ns}:{object}#{relation}`) rather than a second file handle — one
//! `Kvlog`, one more coordinate, same primitive. `ns` is a tenant id, an app namespace, or both
//! composed (`"acme/billing"`) — the tuple store doesn't care, it's just a string prefix.
//!
//! Membership at one key is the NB Set face (presence, idempotent — `relAddSubject`/`relRemoveSubject`
//! are proven exact duals in the Lean source, `native_decide`d), realized as a space-joined subject
//! list, exactly as the proof does it — not a second membership representation.

use crate::kvlog::Kvlog;

/// `{ns}:{object}#{relation}` — the tuple's storage key. Matches the proof's `{object}#{relation}`
/// with the namespace folded in as a prefix rather than a second collection.
pub(crate) fn tuple_key(ns: &str, object: &str, relation: &str) -> String {
    format!("{ns}:{object}#{relation}")
}

/// Add `subject` to a space-joined member list — idempotent (the NB Set face: presence, not count).
/// Exact Rust twin of `Iotadb.lean`'s `relAddSubject`.
pub(crate) fn add_subject(cur: &str, subject: &str) -> String {
    let members: Vec<&str> = cur.split(' ').filter(|s| !s.is_empty()).collect();
    if members.contains(&subject) {
        cur.to_string()
    } else if cur.is_empty() {
        subject.to_string()
    } else {
        format!("{cur} {subject}")
    }
}

/// Remove `subject` from a space-joined member list — the NB Set face's remove, the exact dual of
/// [`add_subject`]. `None` means the relation is now empty (the caller should delete the key, not
/// store `""`, so a later add starts clean). Exact Rust twin of `Iotadb.lean`'s `relRemoveSubject`.
pub(crate) fn remove_subject(cur: &str, subject: &str) -> Option<String> {
    let remaining: Vec<&str> = cur
        .split(' ')
        .filter(|s| !s.is_empty() && *s != subject)
        .collect();
    if remaining.is_empty() {
        None
    } else {
        Some(remaining.join(" "))
    }
}

/// Write a relation tuple: `object#relation @ subject`, within namespace `ns`. Idempotent — writing
/// the same tuple twice is the same as once (authzed's `OPERATION_TOUCH` semantics).
///
/// # Errors
/// Any `Kvlog` I/O failure.
pub fn write(
    rel: &mut Kvlog,
    ns: &str,
    object: &str,
    relation: &str,
    subject: &str,
) -> std::io::Result<()> {
    let key = tuple_key(ns, object, relation);
    let cur = rel.get(&key).unwrap_or("").to_string();
    rel.set(&key, &add_subject(&cur, subject))
}

/// The relation/object-type names that only ever move forward: a tuple in one of them records a
/// revocation or a suspension, and deleting it would silently un-revoke. `CredentialStore` makes the
/// set configurable; this is the default.
pub const DEFAULT_MONOTONE: [&str; 2] = ["revoked", "suspended"];

/// Is `object#relation` a monotone tuple? True when `relation` or `object` (or the object's type, the
/// part before the first `:`) is named in `extra` or in [`DEFAULT_MONOTONE`] — and unconditionally for
/// `revoked#actor`, the delegation-revocation tuple, which no configuration can remove from the set.
#[must_use]
pub fn is_monotone(
    object: &str,
    relation: &str,
    extra: &std::collections::BTreeSet<String>,
) -> bool {
    if object == "revoked" && relation == "actor" {
        return true;
    }
    let obj_type = object.split(':').next().unwrap_or(object);
    [relation, object, obj_type]
        .iter()
        .any(|n| DEFAULT_MONOTONE.contains(n) || extra.contains(*n))
}

/// Remove `subject` from `object#relation`'s membership within namespace `ns` — the dual of
/// [`write`]. Removing an absent subject, or from an absent tuple, is a no-op.
///
/// **Revocation only moves forward:** this refuses (`PermissionDenied`, carrying a
/// [`crate::error::MonotoneViolation`]) to touch `revoked#actor` or any [`DEFAULT_MONOTONE`] relation.
/// The deliberate admin escape hatch is [`delete_unchecked`].
///
/// # Errors
/// `PermissionDenied` for a monotone tuple; any `Kvlog` I/O failure.
pub fn delete(
    rel: &mut Kvlog,
    ns: &str,
    object: &str,
    relation: &str,
    subject: &str,
) -> std::io::Result<()> {
    if is_monotone(object, relation, &std::collections::BTreeSet::new()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            crate::error::MonotoneViolation {
                object: object.to_string(),
                relation: relation.to_string(),
            },
        ));
    }
    delete_unchecked(rel, ns, object, relation, subject)
}

/// [`delete`] without the monotone guard. Only for a caller that has its own authorization and audit
/// story (`CredentialStore::rel_delete_unchecked` records an audit event and bumps the epoch).
///
/// # Errors
/// Any `Kvlog` I/O failure.
pub fn delete_unchecked(
    rel: &mut Kvlog,
    ns: &str,
    object: &str,
    relation: &str,
    subject: &str,
) -> std::io::Result<()> {
    let key = tuple_key(ns, object, relation);
    let Some(cur) = rel.get(&key) else {
        return Ok(());
    };
    match remove_subject(cur, subject) {
        Some(remaining) => rel.set(&key, &remaining),
        None => rel.del(&key),
    }
}

/// **`check`** — is `subject` reachable from `object#relation` within namespace `ns`, expanding
/// through userset-shaped members transitively? Exact Rust twin of `Iotadb.lean`'s `reach`: a
/// worklist fixpoint over the frontier, starting at `object#relation` itself. A member that is
/// itself a userset reference (contains `#`, e.g. `"group:eng#member"`) is added to the frontier —
/// this is the whole computed-userset/nested-group mechanism, not a separate feature.
///
/// This is a real graph search, not a bespoke SQL-style query: pass a cycle-free tuple graph (the
/// same assumption authzed itself makes — a relation referencing itself transitively is a schema
/// bug, not a runtime case to silently tolerate). `seen` guards against infinite loops on a
/// malformed graph regardless.
#[must_use]
pub fn check(rel: &Kvlog, ns: &str, object: &str, relation: &str, subject: &str) -> bool {
    let start = format!("{object}#{relation}");
    let mut frontier: Vec<String> = vec![start];
    let mut seen: Vec<String> = Vec::new();
    while let Some(node) = frontier.pop() {
        if seen.contains(&node) {
            continue;
        }
        let edge = rel.get(&format!("{ns}:{node}")).unwrap_or("");
        let edge_members: Vec<&str> = edge.split(' ').filter(|s| !s.is_empty()).collect();
        if edge_members.contains(&subject) {
            return true;
        }
        seen.push(node.clone());
        for m in edge_members {
            if m.contains('#') && !seen.contains(&m.to_string()) {
                frontier.push(m.to_string());
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(format!("rel_{name}"));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn write_is_idempotent() {
        let dir = scratch("idem");
        let mut rel = Kvlog::open(&dir, "rel").unwrap();
        write(&mut rel, "acme", "doc:1", "viewer", "user:alice").unwrap();
        write(&mut rel, "acme", "doc:1", "viewer", "user:alice").unwrap();
        assert!(check(&rel, "acme", "doc:1", "viewer", "user:alice"));
        assert_eq!(rel.get("acme:doc:1#viewer"), Some("user:alice"));
    }

    #[test]
    fn delete_is_the_exact_dual_of_write() {
        let dir = scratch("dual");
        let mut rel = Kvlog::open(&dir, "rel").unwrap();
        write(&mut rel, "acme", "doc:1", "viewer", "user:alice").unwrap();
        delete(&mut rel, "acme", "doc:1", "viewer", "user:alice").unwrap();
        assert!(!check(&rel, "acme", "doc:1", "viewer", "user:alice"));
        assert_eq!(
            rel.get("acme:doc:1#viewer"),
            None,
            "empty relation is deleted, not stored as \"\""
        );
    }

    #[test]
    fn delete_absent_subject_is_a_noop() {
        let dir = scratch("noop");
        let mut rel = Kvlog::open(&dir, "rel").unwrap();
        write(&mut rel, "acme", "doc:1", "viewer", "user:alice").unwrap();
        delete(&mut rel, "acme", "doc:1", "viewer", "user:bob").unwrap();
        assert_eq!(rel.get("acme:doc:1#viewer"), Some("user:alice"));
    }

    #[test]
    fn direct_membership_check() {
        let dir = scratch("direct");
        let mut rel = Kvlog::open(&dir, "rel").unwrap();
        write(&mut rel, "acme", "doc:1", "viewer", "user:alice").unwrap();
        assert!(check(&rel, "acme", "doc:1", "viewer", "user:alice"));
        assert!(!check(&rel, "acme", "doc:1", "viewer", "user:bob"));
    }

    /// The whole computed-userset mechanism: `doc:1#viewer @ group:eng#member`, and separately
    /// `group:eng#member @ user:alice` — alice can view doc:1 through group membership, with no
    /// separate "expand" feature; it's the same `reach` frontier picking up the userset reference.
    #[test]
    fn transitive_through_a_userset_reference() {
        let dir = scratch("transitive");
        let mut rel = Kvlog::open(&dir, "rel").unwrap();
        write(&mut rel, "acme", "doc:1", "viewer", "group:eng#member").unwrap();
        write(&mut rel, "acme", "group:eng", "member", "user:alice").unwrap();
        assert!(
            check(&rel, "acme", "doc:1", "viewer", "user:alice"),
            "alice reaches doc:1#viewer via group:eng#member"
        );
        assert!(!check(&rel, "acme", "doc:1", "viewer", "user:bob"));
    }

    #[test]
    fn multi_level_nesting() {
        let dir = scratch("nested");
        let mut rel = Kvlog::open(&dir, "rel").unwrap();
        // org:acme#member -> team:core#member -> user:alice ; doc:1#viewer -> org:acme#member
        write(&mut rel, "t1", "doc:1", "viewer", "org:acme#member").unwrap();
        write(&mut rel, "t1", "org:acme", "member", "team:core#member").unwrap();
        write(&mut rel, "t1", "team:core", "member", "user:alice").unwrap();
        assert!(check(&rel, "t1", "doc:1", "viewer", "user:alice"));
    }

    #[test]
    fn namespaces_are_isolated() {
        let dir = scratch("ns_isolated");
        let mut rel = Kvlog::open(&dir, "rel").unwrap();
        write(&mut rel, "tenant_a", "doc:1", "viewer", "user:alice").unwrap();
        assert!(check(&rel, "tenant_a", "doc:1", "viewer", "user:alice"));
        assert!(
            !check(&rel, "tenant_b", "doc:1", "viewer", "user:alice"),
            "a tuple in tenant_a must not leak into tenant_b"
        );
    }

    #[test]
    fn cycle_safe() {
        let dir = scratch("cycle");
        let mut rel = Kvlog::open(&dir, "rel").unwrap();
        // a#r -> b#r -> a#r (malformed, but must terminate, not loop forever)
        write(&mut rel, "t", "a", "r", "b#r").unwrap();
        write(&mut rel, "t", "b", "r", "a#r").unwrap();
        assert!(!check(&rel, "t", "a", "r", "user:nobody"));
    }

    #[test]
    fn delete_refuses_monotone_tuples_but_unchecked_can() {
        let dir = scratch("monotone");
        let mut rel = Kvlog::open(&dir, "rel").unwrap();
        for (object, relation) in [
            ("revoked", "actor"),
            ("user:alice", "suspended"),
            ("group:x", "revoked"),
            ("suspended:acct", "member"),
        ] {
            write(&mut rel, "t", object, relation, "user:alice").unwrap();
            let e = delete(&mut rel, "t", object, relation, "user:alice").unwrap_err();
            assert_eq!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied,
                "{object}#{relation}"
            );
            assert!(e
                .get_ref()
                .and_then(|i| i.downcast_ref::<crate::error::MonotoneViolation>())
                .is_some());
            assert!(
                check(&rel, "t", object, relation, "user:alice"),
                "{object}#{relation} must survive"
            );
        }
        delete_unchecked(&mut rel, "t", "revoked", "actor", "user:alice").unwrap();
        assert!(!check(&rel, "t", "revoked", "actor", "user:alice"));
    }
}

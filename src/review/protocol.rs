//! Protocol pre-registration: hash it, lock it, and never edit it again.
//!
//! A review that changes its protocol after it has seen the evidence is not a review of the
//! question it claims to have asked. So the protocol here is **locked**: the moment it is
//! registered, its content is hashed and the hash is part of the record. From then on:
//!
//! - the content may not change — [`verify_protocol`] recomputes the hash and refuses a
//!   protocol whose bytes no longer match;
//! - a change is a **new version** — [`new_version`] produces version *n+1*, unlocked, with
//!   the previous version still in the record. Nothing is edited and nothing is overwritten;
//! - no screening record may exist before the lock — [`ensure_locked`] is the gate the store
//!   calls before it accepts a decision.
//!
//! ## The canonical bytes
//!
//! The hash is over a **canonical encoding**, not over a serialization format: every field is
//! written length-prefixed, in a fixed order, so no two different protocol contents can
//! produce the same bytes, and no reordering of a JSON object can change the digest. The
//! encoding is written out by hand rather than derived from `serde` so that the digest stays
//! stable if the struct ever gains a field: a new field must be added to [`canonical_bytes`]
//! deliberately, and the compiler then points at every place that has to decide what a new
//! field means for an old protocol's hash.

use crate::review::schema::{Criterion, Protocol};

/// Why a protocol operation was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    /// The protocol is already locked; a change is a new version, not an edit.
    AlreadyLocked {
        /// The protocol's identifier.
        id: String,
        /// The version that is locked.
        version: u32,
    },
    /// The protocol is not locked yet.
    NotLocked {
        /// The protocol's identifier.
        id: String,
    },
    /// The protocol's content does not match its recorded hash.
    HashMismatch {
        /// The protocol's identifier.
        id: String,
        /// The hash the record claims.
        recorded: String,
        /// The hash the content actually has.
        computed: String,
    },
    /// A screening record was offered before the protocol was locked.
    ScreeningBeforeLock {
        /// The protocol's identifier.
        id: String,
    },
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtocolError::AlreadyLocked { id, version } => {
                write!(
                    f,
                    "protocol {id} v{version} is locked: a change is a new version, never an edit"
                )
            }
            ProtocolError::NotLocked { id } => write!(f, "protocol {id} is not locked"),
            ProtocolError::HashMismatch {
                id,
                recorded,
                computed,
            } => {
                write!(f, "protocol {id} does not match its hash: recorded {recorded}, computed {computed}")
            }
            ProtocolError::ScreeningBeforeLock { id } => {
                write!(
                    f,
                    "protocol {id} is not locked: no screening record may exist before the lock"
                )
            }
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Append a length-prefixed string to the canonical buffer.
fn put_str(buf: &mut Vec<u8>, value: &str) {
    buf.extend_from_slice(&(value.len() as u64).to_be_bytes());
    buf.extend_from_slice(value.as_bytes());
}

/// Append a length-prefixed list of strings.
fn put_str_list(buf: &mut Vec<u8>, values: &[String]) {
    buf.extend_from_slice(&(values.len() as u64).to_be_bytes());
    for value in values {
        put_str(buf, value);
    }
}

/// Append a length-prefixed list of criteria.
fn put_criteria(buf: &mut Vec<u8>, values: &[Criterion]) {
    buf.extend_from_slice(&(values.len() as u64).to_be_bytes());
    for value in values {
        put_str(buf, &value.id);
        put_str(buf, &value.text);
    }
}

/// The canonical bytes of a protocol's content.
///
/// Every field except the lock state and the hash itself is included: the hash covers *what the
/// protocol says*, not *when it was sealed*.
#[must_use]
pub fn canonical_bytes(protocol: &Protocol) -> Vec<u8> {
    let mut buf = Vec::new();
    put_str(&mut buf, &protocol.id);
    buf.extend_from_slice(&protocol.version.to_be_bytes());
    put_str(&mut buf, &protocol.question);
    put_str_list(&mut buf, &protocol.search_strings);
    put_criteria(&mut buf, &protocol.inclusion);
    put_criteria(&mut buf, &protocol.exclusion);
    put_str(&mut buf, &protocol.analysis_plan);
    put_str(&mut buf, &protocol.search_cutoff);
    buf
}

/// The hash of a protocol's content: SHA-256 over its canonical bytes, hex.
#[must_use]
pub fn protocol_hash(protocol: &Protocol) -> String {
    crate::sha256_bytes(&canonical_bytes(protocol))
}

/// Lock a protocol: hash its content and record the hash.
///
/// Refuses a protocol that is already locked — that is the "a change after lock is a new
/// protocol version, never an edit" rule, enforced rather than documented.
pub fn lock_protocol(protocol: &mut Protocol, at_ms: u64) -> Result<String, ProtocolError> {
    if protocol.locked {
        return Err(ProtocolError::AlreadyLocked {
            id: protocol.id.clone(),
            version: protocol.version,
        });
    }
    let hash = protocol_hash(protocol);
    protocol.hash = hash.clone();
    protocol.locked = true;
    protocol.locked_at_ms = at_ms;
    Ok(hash)
}

/// The next version of a protocol: version *n+1*, unlocked, empty hash.
///
/// The previous version is not touched — the caller keeps it, and the store keeps every version
/// it has ever seen, so the history of what the review promised and when is itself auditable.
#[must_use]
pub fn new_version(previous: &Protocol) -> Protocol {
    Protocol {
        id: previous.id.clone(),
        version: previous.version.saturating_add(1),
        question: previous.question.clone(),
        search_strings: previous.search_strings.clone(),
        inclusion: previous.inclusion.clone(),
        exclusion: previous.exclusion.clone(),
        analysis_plan: previous.analysis_plan.clone(),
        search_cutoff: previous.search_cutoff.clone(),
        locked: false,
        hash: String::new(),
        locked_at_ms: 0,
    }
}

/// Verify that a protocol's content still matches its recorded hash.
pub fn verify_protocol(protocol: &Protocol) -> Result<(), ProtocolError> {
    if !protocol.locked {
        return Err(ProtocolError::NotLocked {
            id: protocol.id.clone(),
        });
    }
    let computed = protocol_hash(protocol);
    if computed != protocol.hash {
        return Err(ProtocolError::HashMismatch {
            id: protocol.id.clone(),
            recorded: protocol.hash.clone(),
            computed,
        });
    }
    Ok(())
}

/// The gate a screening record must pass: the protocol has to be locked and intact.
pub fn ensure_locked(protocol: &Protocol) -> Result<(), ProtocolError> {
    if !protocol.locked {
        return Err(ProtocolError::ScreeningBeforeLock {
            id: protocol.id.clone(),
        });
    }
    verify_protocol(protocol)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn protocol() -> Protocol {
        let mut protocol = Protocol::new("prisma-demo", "Does X improve Y?", "2024-06-30");
        protocol.search_strings = vec!["(x AND y)".into(), "x[Title]".into()];
        protocol.inclusion = vec![Criterion {
            id: "i1".into(),
            text: "RCTs of X".into(),
        }];
        protocol.exclusion = vec![Criterion {
            id: "e1".into(),
            text: "Not X".into(),
        }];
        protocol.analysis_plan = "Random-effects meta-analysis.".into();
        protocol
    }

    #[test]
    fn the_hash_covers_every_field_of_the_content() {
        let base = protocol();
        let hash = protocol_hash(&base);
        for mutate in [
            |p: &mut Protocol| p.question = "something else".into(),
            |p: &mut Protocol| p.search_strings.push("extra".into()),
            |p: &mut Protocol| p.inclusion[0].text = "changed".into(),
            |p: &mut Protocol| p.exclusion[0].id = "e2".into(),
            |p: &mut Protocol| p.analysis_plan = "changed".into(),
            |p: &mut Protocol| p.search_cutoff = "2025-01-01".into(),
            |p: &mut Protocol| p.version = 2,
            |p: &mut Protocol| p.id = "other".into(),
        ] {
            let mut changed = base.clone();
            mutate(&mut changed);
            assert_ne!(
                protocol_hash(&changed),
                hash,
                "a changed field must change the hash"
            );
        }
    }

    #[test]
    fn the_hash_does_not_cover_the_lock_state() {
        let mut protocol = protocol();
        let before = protocol_hash(&protocol);
        protocol.locked = true;
        protocol.hash = "sha256:whatever".into();
        protocol.locked_at_ms = 12345;
        assert_eq!(protocol_hash(&protocol), before);
    }

    #[test]
    fn locking_records_the_hash_and_a_second_lock_is_refused() {
        let mut protocol = protocol();
        let hash = lock_protocol(&mut protocol, 1000).unwrap();
        assert!(protocol.locked);
        assert_eq!(protocol.hash, hash);
        assert_eq!(protocol.locked_at_ms, 1000);
        assert_eq!(
            lock_protocol(&mut protocol, 2000),
            Err(ProtocolError::AlreadyLocked {
                id: "prisma-demo".into(),
                version: 1
            })
        );
    }

    #[test]
    fn editing_a_locked_protocol_is_caught_by_the_hash() {
        let mut protocol = protocol();
        lock_protocol(&mut protocol, 1000).unwrap();
        assert!(verify_protocol(&protocol).is_ok());
        protocol.question = "Does X improve Z?".into();
        assert!(matches!(
            verify_protocol(&protocol),
            Err(ProtocolError::HashMismatch { .. })
        ));
    }

    #[test]
    fn a_change_after_lock_is_a_new_version_and_leaves_the_old_one_alone() {
        let mut protocol = protocol();
        lock_protocol(&mut protocol, 1000).unwrap();
        let original_hash = protocol.hash.clone();

        let mut next = new_version(&protocol);
        assert_eq!(next.version, 2);
        assert!(!next.locked);
        assert!(next.hash.is_empty());
        assert_eq!(
            protocol.hash, original_hash,
            "the locked version is untouched"
        );
        assert_eq!(protocol.version, 1);

        next.question = "Does X improve Z?".into();
        let next_hash = lock_protocol(&mut next, 2000).unwrap();
        assert_ne!(next_hash, original_hash);
    }

    #[test]
    fn screening_before_the_lock_is_refused() {
        let protocol = protocol();
        assert_eq!(
            ensure_locked(&protocol),
            Err(ProtocolError::ScreeningBeforeLock {
                id: "prisma-demo".into()
            })
        );
        let mut locked = protocol.clone();
        lock_protocol(&mut locked, 1).unwrap();
        assert!(ensure_locked(&locked).is_ok());
    }
}

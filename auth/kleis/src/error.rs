//! Typed errors of opening and operating a [`crate::CredentialStore`].
//!
//! `CredentialStore::open` keeps its historical `io::Result` signature; the typed [`StoreError`] is
//! recoverable from the `io::Error` with `err.get_ref().and_then(|e| e.downcast_ref::<StoreError>())`,
//! or returned directly by [`crate::CredentialStore::open_with`].

use crate::kvlog::KvlogError;
use std::fmt;
use std::io;
use std::path::PathBuf;

/// Why a store refused to open.
#[derive(Debug)]
pub enum StoreError {
    /// Plain I/O failure.
    Io(io::Error),
    /// A `.kvlog` is corrupt, torn, or unreadable (names file and offset).
    Kvlog(KvlogError),
    /// Another process (or another store in this process) holds `<dir>/LOCK`.
    Locked {
        path: PathBuf,
        /// What the holder wrote into the lock file (its pid), if readable.
        holder: Option<String>,
    },
    /// The platform cannot take an advisory file lock and the caller did not opt out.
    LockUnsupported { path: PathBuf, source: io::Error },
    /// The external anchor is ahead of this store: it was restored from an older snapshot (or its
    /// data directory was lost). Refuse to serve unless started with
    /// `StoreOptions::acknowledge_rollback(anchor_epoch)`.
    RollbackDetected { anchor_epoch: u64, store_epoch: u64 },
    /// One of the logs is shorter than the store itself recorded at its last security event: a partial
    /// restore or truncation. Same acknowledgement path as [`StoreError::RollbackDetected`].
    LogRegression {
        log: String,
        recorded: u64,
        actual: u64,
        acknowledge_with: u64,
    },
    /// `acknowledge_rollback(x)` was given but `x` is not the epoch the operator was shown.
    RollbackAckMismatch { given: u64, required: u64 },
    /// The anchor and the store disagree about history at the same epoch (different lineage — e.g. a
    /// store from another deployment wired to this anchor, or a forked restore).
    AnchorDiverged { epoch: u64 },
    /// The store is past epoch 0 but the anchor holds nothing: refuse to adopt a blank anchor
    /// silently (it would hide a rollback); set `StoreOptions::initialize_anchor(true)` once.
    AnchorMissing { store_epoch: u64 },
    /// The anchor could not be read (fail closed — never "assume no rollback").
    AnchorUnreadable(io::Error),
    /// A metadata record is unparsable.
    MetaCorrupt { key: String },
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "kleis store: {e}"),
            StoreError::Kvlog(e) => write!(f, "kleis store: {e}"),
            StoreError::Locked { path, holder } => write!(
                f,
                "kleis store: {} is locked by another process{}; exactly one process may own a KLEIS_DIR \
                 (see README: replica topology)",
                path.display(),
                holder.as_deref().map(|h| format!(" ({h})")).unwrap_or_default()
            ),
            StoreError::LockUnsupported { path, source } => write!(
                f,
                "kleis store: cannot lock {}: {source}; refusing to run without single-writer protection",
                path.display()
            ),
            StoreError::RollbackDetected { anchor_epoch, store_epoch } => write!(
                f,
                "kleis store: ROLLBACK DETECTED — the external anchor is at epoch {anchor_epoch} but this \
                 store is at epoch {store_epoch} (restored from an older snapshot, or its data was lost). \
                 Refusing to serve: revocations since that snapshot may be undone. To continue \
                 deliberately start with acknowledge_rollback({anchor_epoch}); that invalidates every \
                 session, one-time code and API key (re-issue/re-attest required)"
            ),
            StoreError::LogRegression { log, recorded, actual, acknowledge_with } => write!(
                f,
                "kleis store: log '{log}' is {actual} bytes but the store recorded {recorded} bytes at its \
                 last security event — a partial restore or truncation. Refusing to serve; to continue \
                 deliberately start with acknowledge_rollback({acknowledge_with})"
            ),
            StoreError::RollbackAckMismatch { given, required } => write!(
                f,
                "kleis store: acknowledge_rollback({given}) does not match the required epoch {required}"
            ),
            StoreError::AnchorDiverged { epoch } => write!(
                f,
                "kleis store: the anchor and the store disagree about history at epoch {epoch} (different \
                 lineage); refusing to serve"
            ),
            StoreError::AnchorMissing { store_epoch } => write!(
                f,
                "kleis store: the store is at epoch {store_epoch} but the anchor is empty; refusing to adopt \
                 a blank anchor silently (start once with initialize_anchor(true) to adopt it)"
            ),
            StoreError::AnchorUnreadable(e) => write!(f, "kleis store: the anchor is unreadable: {e}"),
            StoreError::MetaCorrupt { key } => {
                write!(f, "kleis store: metadata record '{key}' is corrupt")
            }
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StoreError::Io(e) | StoreError::AnchorUnreadable(e) => Some(e),
            StoreError::Kvlog(e) => Some(e),
            StoreError::LockUnsupported { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

impl From<KvlogError> for StoreError {
    fn from(e: KvlogError) -> Self {
        StoreError::Kvlog(e)
    }
}

impl From<StoreError> for io::Error {
    fn from(e: StoreError) -> io::Error {
        let kind = match &e {
            StoreError::Io(e) | StoreError::AnchorUnreadable(e) => e.kind(),
            StoreError::Kvlog(_) | StoreError::MetaCorrupt { .. } => io::ErrorKind::InvalidData,
            StoreError::Locked { .. } => io::ErrorKind::WouldBlock,
            StoreError::LockUnsupported { .. } => io::ErrorKind::Unsupported,
            StoreError::RollbackDetected { .. }
            | StoreError::LogRegression { .. }
            | StoreError::RollbackAckMismatch { .. }
            | StoreError::AnchorDiverged { .. }
            | StoreError::AnchorMissing { .. } => io::ErrorKind::PermissionDenied,
        };
        io::Error::new(kind, e)
    }
}

/// Returned (inside an `io::Error`) by a security-relevant write whose new head could not be
/// published to the external anchor while the store runs with `AnchorPolicy::FailClosed`. The change
/// was NOT applied (the epoch event is journaled first, the change only follows a successful
/// publish); further security-relevant writes fail until [`crate::CredentialStore::retry_anchor`]
/// succeeds.
#[derive(Debug)]
pub struct AnchorUnavailable {
    pub epoch: u64,
    pub reason: String,
}

impl fmt::Display for AnchorUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "kleis anchor unavailable at epoch {}: {} (the change was NOT applied; \
             further security-relevant writes are refused until the anchor recovers, then retry)",
            self.epoch, self.reason
        )
    }
}

impl std::error::Error for AnchorUnavailable {}

/// Returned (inside an `io::Error` of kind `PermissionDenied`) when a caller tries to delete a
/// monotone tuple through the ordinary path.
#[derive(Debug)]
pub struct MonotoneViolation {
    pub object: String,
    pub relation: String,
}

impl fmt::Display for MonotoneViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "refusing to delete {}#{}: revocation/suspension relations only move forward \
             (use rel_delete_unchecked from an explicitly named admin path)",
            self.object, self.relation
        )
    }
}

impl std::error::Error for MonotoneViolation {}

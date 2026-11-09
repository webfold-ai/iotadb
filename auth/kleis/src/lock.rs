//! The single-writer lock: an exclusive advisory lock on `<dir>/LOCK`, held for the life of the
//! store, so two processes can never share one `KLEIS_DIR`.
//!
//! Uses `std::fs::File::try_lock` (stable since Rust 1.89): `flock(2)` on Linux/BSD/macOS,
//! `LockFileEx` on Windows. `flock` locks belong to the open file description, so a second store in
//! the *same* process is refused too, and the kernel releases the lock when the process dies —
//! there is no stale-lock cleanup to get wrong.
//!
//! Limits (documented in the README): advisory locks are not reliable on every network filesystem
//! (NFS, some FUSE); keep KLEIS_DIR on a local disk. A process that does not go through kleis can
//! ignore an advisory lock.

use crate::error::StoreError;
use crate::kvlog::{create_dir_all_durable, private_open, sync_dir, tighten, PermFix};
use std::fs::{File, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// An acquired `<dir>/LOCK`. Dropping it releases the lock.
pub struct DirLock {
    file: File,
    path: PathBuf,
    perm_fixes: Vec<PermFix>,
}

impl DirLock {
    /// Take the exclusive lock on `<dir>/LOCK` (creating the directory and file, durably, if needed).
    ///
    /// # Errors
    /// [`StoreError::Locked`] if someone else holds it; [`StoreError::LockUnsupported`] if the
    /// platform/filesystem cannot lock; [`StoreError::Io`] otherwise.
    pub fn acquire(dir: &Path) -> Result<DirLock, StoreError> {
        create_dir_all_durable(dir)?;
        let path = dir.join("LOCK");
        let mut perm_fixes: Vec<PermFix> = tighten(dir, 0o700)?.into_iter().collect();
        let existed = path.exists();
        let mut file = private_open(false).read(true).open(&path)?;
        perm_fixes.extend(tighten(&path, 0o600)?);
        if !existed {
            file.sync_all()?;
            sync_dir(dir)?;
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let mut holder = String::new();
                let _ = file.read_to_string(&mut holder);
                let holder = holder.trim();
                return Err(StoreError::Locked {
                    path,
                    holder: (!holder.is_empty()).then(|| holder.chars().take(64).collect()),
                });
            }
            Err(TryLockError::Error(source)) => {
                return Err(if source.kind() == std::io::ErrorKind::Unsupported {
                    StoreError::LockUnsupported { path, source }
                } else {
                    StoreError::Io(source)
                });
            }
        }
        // Diagnostics only (the lock, not the content, is the authority). Best effort.
        let _ = file
            .set_len(0)
            .and_then(|()| file.seek(SeekFrom::Start(0)).map(|_| ()))
            .and_then(|()| file.write_all(format!("pid {}\n", std::process::id()).as_bytes()));
        Ok(DirLock {
            file,
            path,
            perm_fixes,
        })
    }

    /// Permission tightenings performed on the data directory and the lock file.
    #[must_use]
    pub fn perm_fixes(&self) -> &[PermFix] {
        &self.perm_fixes
    }

    /// The lock file's path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DirLock {
    fn drop(&mut self) {
        // Closing the descriptor releases it anyway; unlock explicitly so a leaked dup() cannot hold it.
        let _ = self.file.unlock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        p.push(".scratch");
        p.push(format!("lock_{name}"));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    #[test]
    fn second_acquirer_is_refused_with_a_clear_error_and_release_works() {
        let dir = scratch("basic");
        let a = DirLock::acquire(&dir).unwrap();
        match DirLock::acquire(&dir)
            .err()
            .expect("second lock must be refused")
        {
            StoreError::Locked { path, holder } => {
                assert!(path.ends_with("LOCK"));
                assert!(
                    holder.unwrap().starts_with("pid "),
                    "holder pid is reported"
                );
            }
            other => panic!("wrong error: {other:?}"),
        }
        let msg = DirLock::acquire(&dir).err().unwrap().to_string();
        assert!(
            msg.contains("locked by another process") && msg.contains("LOCK"),
            "{msg}"
        );
        drop(a);
        DirLock::acquire(&dir).expect("lock is released on drop");
    }
}

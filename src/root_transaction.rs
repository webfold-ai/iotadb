//! Optimistic single-ref publication over the existing Lorelake immutable roots.
//!
//! Begin captures only the named ref and content hash. The caller's working set
//! is a borrowed replacement or append delta; staging allocates no chunks and
//! advances no ref. Commit compares the captured root under the existing
//! exclusive owner borrow, before calling the ordinary content-addressed commit
//! or streaming append. Rollback simply discards the token and working set.
//!
//! This compares root content identity, not a generation counter. It is local
//! to one in-process writer and one ref; it is not a cross-process durable CAS,
//! SQL session transaction, multi-ref commit, credential, or global MVCC lock.
//! Physical persistence is the existing separate `seal_to_dir` boundary.
use crate::{IndexInput, Lorelake, Version};

#[derive(Debug, PartialEq, Eq)]
pub enum RootCommitError {
    /// Another owner operation advanced, created or removed the named ref.
    Conflict {
        expected: Option<String>,
        actual: Option<String>,
    },
    /// A streaming append needs an existing root; use replacement to create it.
    NoBase,
    /// A named base manifest or referenced chunk/index is not known locally.
    MissingBase,
    /// The projected complete artifact extent cannot be represented by usize.
    SizeOverflow,
}

/// Opaque, one-use local root snapshot token; it carries no mutation authority.
#[derive(Debug)]
pub struct RootTransaction {
    ref_name: String,
    expected: Option<String>,
}

/// The caller's immutable byte ranges. No newly staged data enters the chunk
/// store until the root comparison succeeds. A caller may prepare these bytes
/// from selected rows/columns without cloning the whole lake.
pub struct PreparedRoot<'a> {
    tx: RootTransaction,
    append: bool,
    data: &'a [u8],
    indexes: &'a [IndexInput<'a>],
}

#[derive(Debug, PartialEq, Eq)]
pub struct RootCommit {
    pub ref_name: String,
    pub previous: Option<String>,
    pub version: String,
}

impl Lorelake {
    /// Capture the content-addressed root without cloning its manifest or data.
    #[must_use]
    pub fn begin_root_transaction(&self, ref_name: &str) -> RootTransaction {
        RootTransaction {
            ref_name: ref_name.to_owned(),
            expected: self.resolve_ref(ref_name),
        }
    }
}

impl RootTransaction {
    /// The pinned historical root, usable with the ordinary checkout/read APIs.
    pub fn expected_root(&self) -> Option<&str> {
        self.expected.as_deref()
    }

    #[must_use]
    pub fn stage_replace<'a>(
        self,
        data: &'a [u8],
        indexes: &'a [IndexInput<'a>],
    ) -> PreparedRoot<'a> {
        PreparedRoot {
            tx: self,
            append: false,
            data,
            indexes,
        }
    }

    #[must_use]
    pub fn stage_append<'a>(
        self,
        data: &'a [u8],
        indexes: &'a [IndexInput<'a>],
    ) -> PreparedRoot<'a> {
        PreparedRoot {
            tx: self,
            append: true,
            data,
            indexes,
        }
    }

    /// Cancel an unstaged transaction. The lake has not been touched.
    pub fn rollback(self) {}
}

/// Check extent arithmetic and known-object membership before any publication.
/// Membership does not re-read/hash all backed bytes: ordinary checkout still
/// performs its existing integrity checks. This is not a disk integrity scan.
fn base_complete(lake: &Lorelake, v: &Version) -> bool {
    lake.has_all_chunks(&v.chunk_hashes) && v.toc.iter().all(|seg| lake.has_chunk(&seg.hash))
}
fn check_extent(
    base: Option<&Version>,
    data: &[u8],
    indexes: &[IndexInput<'_>],
) -> Result<(), RootCommitError> {
    let mut total = data.len();
    if let Some(base) = base {
        total = total
            .checked_add(base.total_bytes)
            .ok_or(RootCommitError::SizeOverflow)?;
        for seg in &base.toc {
            total = total
                .checked_add(seg.len)
                .ok_or(RootCommitError::SizeOverflow)?;
        }
    }
    for index in indexes {
        total = total
            .checked_add(index.bytes.len())
            .ok_or(RootCommitError::SizeOverflow)?;
    }
    Ok(())
}

impl PreparedRoot<'_> {
    /// Consume the prepared working set, compare the current root, then reuse
    /// the original publishing primitive. Conflicts/missing bases/overflow leave
    /// the existing ref, manifests and chunks unchanged. There is no retry or
    /// merge guess; the caller can read the new base and intentionally restage.
    pub fn commit(self, lake: &mut Lorelake) -> Result<RootCommit, RootCommitError> {
        let actual = lake.resolve_ref(&self.tx.ref_name);
        if actual != self.tx.expected {
            return Err(RootCommitError::Conflict {
                expected: self.tx.expected,
                actual,
            });
        }
        let base = match &self.tx.expected {
            Some(hash) => {
                let version = lake.get_version(hash).ok_or(RootCommitError::MissingBase)?;
                if !base_complete(lake, version) {
                    return Err(RootCommitError::MissingBase);
                }
                Some(version)
            }
            None if self.append => return Err(RootCommitError::NoBase),
            None => None,
        };
        check_extent(
            if self.append { base } else { None },
            self.data,
            self.indexes,
        )?;
        let version = if self.append {
            lake.append_indexed(&self.tx.ref_name, self.data, self.indexes)
                .ok_or(RootCommitError::MissingBase)?
        } else {
            lake.commit_indexed_onto(
                &self.tx.ref_name,
                self.data,
                self.indexes,
                self.tx.expected.iter().cloned().collect(),
            )
        };
        Ok(RootCommit {
            ref_name: self.tx.ref_name,
            previous: self.tx.expected,
            version,
        })
    }

    /// Discard the working set. No store mutation was performed at staging.
    pub fn rollback(self) {}
}

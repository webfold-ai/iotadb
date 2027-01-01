//! # The path tree — a commit that is a repository, not a blob
//!
//! [`Version`](crate::Version) is a flat list of chunk hashes: a byte commit. That is the right
//! shape for a document, a room or a lake, and the wrong shape for a repository, where the
//! question is never "give me the bytes" but "give me `src/lib.rs` at this revision" and "what is
//! in `src/`".
//!
//! This module adds the missing layer **without adding a store**: a tree is an object whose bytes
//! go through the same [`ChunkStore::put_chunk`](crate::ChunkStore) every other commit uses, so
//! dedup, `absorb`, `fork_ref`, `seal_to_dir` and peer sync need no change to keep working. A
//! tree commit is a `Version` whose single chunk IS the encoded tree — the existing format, used
//! for a directory listing instead of a file body. Blobs are ordinary chunks, so the same file at
//! two paths (and at two revisions) is stored once.
//!
//! ```text
//!   tree object (sorted, canonical bytes) ─┬─ path → blob hash, mode, size
//!                                          └─ committed as Version{ chunk_hashes: [tree] }
//!   blob objects: unchanged `put_chunk` — content-addressed, deduped with every other commit
//! ```
//!
//! ## Why sorted and canonical
//!
//! The encoding is a function of the *set* of entries, not the order they were inserted in: two
//! peers that snapshot the same worktree produce byte-identical tree objects and therefore the
//! same version hash. That is the same property the segment writer is built to have (§3 of the
//! lex format) and it is what makes a merge a comparison instead of a reconciliation.
//!
//! ## What it is not
//!
//! Not git's object model: no packed deltas, no submodule entries, no `.git`-compatible hashing.
//! A `Mode` carries the three distinctions a checkout actually needs (executable, symlink, file).
//! Not a permissions model: `uid`/`gid` are not content, and a repository that stores them makes
//! every checkout a different tree.
//!
//! Not a parser and not a walk: the caller decides which files exist (see `iotadb-codeindex`,
//! which walks a worktree with the same skip list) and hands the entries here.

mod changes;
pub mod packed;
pub use changes::tracked::TrackedInputs;
pub use changes::projection::{ProjectionError, ProjectionReport};
pub use changes::{ChangeError, TreeChanges};

use std::fmt;

use wirefold::crypto::{blake3, to_hex};

use crate::{Lorelake, Version};

/// The chunk address of `bytes` — BLAKE3 hex, the same hash `ChunkStore::put_chunk` returns, so a
/// tree's stated hash and its stored key are the same string by construction.
fn content_hash_hex(bytes: &[u8]) -> String {
    to_hex(&blake3(bytes))
}

/// How an entry is checked out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Mode {
    /// A regular file.
    Blob,
    /// A regular file with the executable bit.
    Exec,
    /// A symlink; the blob is the link target.
    Symlink,
}

impl Mode {
    /// The wire letter used in the encoding (`f`, `x`, `l`) — one byte, so a listing stays small.
    #[must_use]
    pub fn code(self) -> char {
        match self {
            Mode::Blob => 'f',
            Mode::Exec => 'x',
            Mode::Symlink => 'l',
        }
    }

    /// Parse a wire letter; `None` for anything else (a foreign tree is refused, not guessed).
    #[must_use]
    pub fn from_code(c: char) -> Option<Self> {
        match c {
            'f' => Some(Mode::Blob),
            'x' => Some(Mode::Exec),
            'l' => Some(Mode::Symlink),
            _ => None,
        }
    }
}

/// One path in a tree.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TreeEntry {
    /// Repository-relative, `/`-separated, never absolute, never containing `..`.
    pub path: String,
    /// Hash of the blob in the chunk store.
    pub blob: String,
    /// Blob length in bytes, so a listing is answerable without reading every blob.
    pub bytes: usize,
    /// File kind.
    pub mode: Mode,
}

/// Why a set of entries is not a tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeError {
    /// Two entries claim the same path.
    DuplicatePath(String),
    /// Absolute, empty, `..`-containing, or NUL-containing path.
    InvalidPath(String),
    /// A blob hash that cannot be a chunk address (empty or non-hex).
    InvalidBlob(String),
}

impl TreeError {
    /// The stable machine-readable code — the same discipline as every other refusal in the
    /// engine: a caller switches on a code, never on prose.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            TreeError::DuplicatePath(_) => "duplicate_path",
            TreeError::InvalidPath(_) => "invalid_path",
            TreeError::InvalidBlob(_) => "invalid_blob",
        }
    }
}

impl fmt::Display for TreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TreeError::DuplicatePath(p) => write!(f, "duplicate path: {p}"),
            TreeError::InvalidPath(p) => write!(f, "invalid path: {p}"),
            TreeError::InvalidBlob(h) => write!(f, "invalid blob hash: {h}"),
        }
    }
}

impl std::error::Error for TreeError {}

/// The first line of an encoded tree. Its presence is how a reader knows a version's chunk is a
/// directory listing rather than a file body.
pub const TREE_MAGIC: &str = "IOTATREE1";

/// A canonical directory listing: entries sorted by path, no duplicates, no invalid paths.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tree {
    entries: Vec<TreeEntry>,
}

impl Tree {
    /// Build a tree from entries, sorting them by path.
    ///
    /// # Errors
    /// [`TreeError`] on a duplicate path, an invalid path, or an unusable blob hash. A tree with
    /// one bad entry is not a tree that checks out: it is refused at construction, so no caller
    /// has to re-validate before `commit_tree`.
    pub fn new(entries: impl IntoIterator<Item = TreeEntry>) -> Result<Self, TreeError> {
        let mut entries: Vec<TreeEntry> = entries.into_iter().collect();
        for e in &entries {
            if !is_valid_path(&e.path) {
                return Err(TreeError::InvalidPath(e.path.clone()));
            }
            if e.blob.is_empty() || !e.blob.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(TreeError::InvalidBlob(e.blob.clone()));
            }
        }
        entries.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
        for w in entries.windows(2) {
            if w[0].path == w[1].path {
                return Err(TreeError::DuplicatePath(w[0].path.clone()));
            }
        }
        Ok(Tree { entries })
    }

    /// An empty tree — the state of a repository before its first file.
    #[must_use]
    pub fn empty() -> Self {
        Tree {
            entries: Vec::new(),
        }
    }

    /// Every entry, sorted by path.
    #[must_use]
    pub fn entries(&self) -> &[TreeEntry] {
        &self.entries
    }

    /// One path's entry.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&TreeEntry> {
        self.entries
            .binary_search_by(|e| e.path.as_str().cmp(path))
            .ok()
            .map(|i| &self.entries[i])
    }

    /// The entries under a directory prefix, in path order — the directory read.
    ///
    /// `""` is the root. The prefix is matched on a `/` boundary, so `src` does not match
    /// `src2/file`.
    #[must_use]
    pub fn under(&self, dir: &str) -> Vec<&TreeEntry> {
        let dir = dir.trim_end_matches('/');
        if dir.is_empty() {
            return self.entries.iter().collect();
        }
        let with_slash = format!("{dir}/");
        self.entries
            .iter()
            .filter(|e| e.path == dir || e.path.starts_with(&with_slash))
            .collect()
    }

    /// Distinct directory prefixes, sorted — what a file tree widget renders.
    #[must_use]
    pub fn directories(&self) -> Vec<String> {
        let mut dirs: Vec<String> = Vec::new();
        for e in &self.entries {
            let mut idx = 0usize;
            while let Some(off) = e.path[idx..].find('/') {
                let cut = idx + off;
                let dir = &e.path[..cut];
                if dirs.last().map(String::as_str) != Some(dir) && !dirs.iter().any(|d| d == dir) {
                    dirs.push(dir.to_string());
                }
                idx = cut + 1;
            }
        }
        dirs.sort();
        dirs
    }

    /// Total bytes of the tree's own listing (entries), not of the blobs it names.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        self.encode().len()
    }

    /// Encode canonically: magic line, then `mode \t bytes \t blob \t path` per entry, in path
    /// order. Deterministic — the bytes are a function of the entry set alone.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut out = String::with_capacity(32 + self.entries.len() * 80);
        out.push_str(TREE_MAGIC);
        out.push('\n');
        for e in &self.entries {
            out.push_str(&format!(
                "{}\t{}\t{}\t{}\n",
                e.mode.code(),
                e.bytes,
                e.blob,
                e.path
            ));
        }
        out.into_bytes()
    }

    /// Decode an encoded tree. `None` for anything that is not one: a foreign blob is refused
    /// rather than read as a listing.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(bytes).ok()?;
        let mut lines = text.lines();
        if lines.next()? != TREE_MAGIC {
            return None;
        }
        let mut entries = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let mut f = line.splitn(4, '\t');
            let mode = Mode::from_code(f.next()?.chars().next()?)?;
            let bytes: usize = f.next()?.parse().ok()?;
            let blob = f.next()?.to_string();
            let path = f.next()?.to_string();
            entries.push(TreeEntry {
                path,
                blob,
                bytes,
                mode,
            });
        }
        Tree::new(entries).ok()
    }

    /// The tree's address in the chunk store — the hash of its canonical encoding.
    #[must_use]
    pub fn hash(&self) -> String {
        content_hash_hex(&self.encode())
    }
}

/// A path is repository-relative: non-empty, `/`-separated, no `..` or `.` segment, no leading or
/// trailing slash, no NUL, and no repeated slashes.
#[must_use]
pub fn is_valid_path(path: &str) -> bool {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') || path.contains('\\') {
        return false;
    }
    if path.starts_with('/') || path.ends_with('/') || path.contains("//") {
        return false;
    }
    path.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// The tree store side: writing and reading trees through the existing chunk store.
impl Lorelake {
    /// Store a tree and its blobs; returns the tree's hash (its chunk address).
    ///
    /// Blobs are stored first and each one is content-addressed, so re-committing the same worktree
    /// writes nothing new. The tree object itself is `put_chunk`-ed like any other bytes.
    pub fn put_tree(&mut self, tree: &Tree, blobs: &[(&str, &[u8])]) -> String {
        let mut entries = Vec::with_capacity(tree.entries().len());
        for e in tree.entries() {
            let hash = match blobs.iter().find(|(path, _)| *path == e.path) {
                Some((_, body)) => self.put_chunk(body),
                // The caller already put these blobs (a peer sync, a `fork_ref`): trust the
                // entry's address and store only the listing.
                None => e.blob.clone(),
            };
            entries.push(TreeEntry {
                blob: hash,
                ..e.clone()
            });
        }
        let canonical = Tree::new(entries).unwrap_or_else(|_| tree.clone());
        self.put_chunk(&canonical.encode())
    }

    /// Commit a tree as a version: the version's single chunk IS the encoded listing.
    ///
    /// `parents` is passed through exactly as [`commit_onto`](Self::commit_onto) does, so a tree
    /// commit merges with any other version the same way.
    pub fn commit_tree(&mut self, ref_name: &str, tree: &Tree, parents: Vec<String>) -> String {
        let encoded = tree.encode();
        let hash = self.chunks.put_chunk(&encoded);
        let version = Version {
            chunk_hashes: vec![hash],
            parents,
            total_bytes: encoded.len(),
            toc: Vec::new(),
        };
        let version_hash = version.content_hash();
        self.manifests.put(version_hash.clone(), version);
        self.refs.put(ref_name.to_string(), version_hash.clone());
        version_hash
    }

    /// Commit a tree **with** its index segments — the tree and the index in one version's TOC.
    ///
    /// The listing is still the version's single data chunk; the segments go through
    /// [`ChunkStore::put_chunk`](crate::ChunkStore) and are filed in `Version::toc` exactly as
    /// [`commit_indexed`](Self::commit_indexed) files them for a byte commit. So a reader can find
    /// the index that belongs to a tree by `version.segments(IndexKind::Lex)` — no sidecar
    /// directory, no cache, no rebuild.
    pub fn commit_tree_indexed(
        &mut self,
        ref_name: &str,
        tree: &Tree,
        indexes: &[crate::IndexInput<'_>],
        parents: Vec<String>,
    ) -> String {
        let encoded = tree.encode();
        let hash = self.chunks.put_chunk(&encoded);
        let toc = self.file_segments(encoded.len(), indexes);
        let version = Version {
            chunk_hashes: vec![hash],
            parents,
            total_bytes: encoded.len(),
            toc,
        };
        let version_hash = version.content_hash();
        self.manifests.put(version_hash.clone(), version);
        self.refs.put(ref_name.to_string(), version_hash.clone());
        version_hash
    }

    /// The tree a version names, if that version is a tree commit.
    #[must_use]
    pub fn tree_at(&self, version_hash: &str) -> Option<Tree> {
        let version = self.manifests.get(&version_hash.to_string())?;
        if version.chunk_hashes.len() != 1 {
            return None;
        }
        let mut buf = Vec::new();
        if !self
            .chunks
            .read_chunk_into(&version.chunk_hashes[0], &mut buf)
        {
            return None;
        }
        Tree::decode(&buf)
    }

    /// List a version's tree (the root, or one directory).
    #[must_use]
    pub fn ls(&self, version_hash: &str, dir: &str) -> Option<Vec<TreeEntry>> {
        let tree = self.tree_at(version_hash)?;
        Some(tree.under(dir).into_iter().cloned().collect())
    }

    /// One path's bytes at a version — the checkout that a repository needs.
    #[must_use]
    pub fn checkout_path(&self, version_hash: &str, path: &str) -> Option<Vec<u8>> {
        let tree = self.tree_at(version_hash)?;
        let entry = tree.get(path)?;
        let mut out = Vec::with_capacity(entry.bytes);
        if !self.chunks.read_chunk_into(&entry.blob, &mut out) {
            return None;
        }
        Some(out)
    }

    /// The blob hash of `path` at a version — the coordinate the diff face compares.
    #[must_use]
    pub fn blob_at(&self, version_hash: &str, path: &str) -> Option<String> {
        self.tree_at(version_hash)?
            .get(path)
            .map(|e| e.blob.clone())
    }

    /// One path's history along the first-parent line, newest first: `(version, blob or absent)`.
    ///
    /// `None` for the blob means the path did not exist at that version (added later, or deleted).
    /// This is what a blame/rename view walks, and it stops at the root or on a cycle.
    #[must_use]
    pub fn history_of_path(&self, version_hash: &str, path: &str) -> Vec<(String, Option<String>)> {
        let mut out = Vec::new();
        let mut cursor = Some(version_hash.to_string());
        let mut seen = crate::Store::<String, bool>::new();
        while let Some(hash) = cursor {
            if seen.has(&hash) {
                break;
            }
            seen.mark(hash.clone());
            let Some(version) = self.manifests.get(&hash) else {
                break;
            };
            out.push((hash.clone(), self.blob_at(&hash, path)));
            cursor = version.parent().cloned();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, body: &str) -> TreeEntry {
        TreeEntry {
            path: path.to_string(),
            blob: content_hash_hex(body.as_bytes()),
            bytes: body.len(),
            mode: Mode::Blob,
        }
    }

    #[test]
    fn a_tree_sorts_and_encodes_canonically() {
        let a = Tree::new(vec![entry("src/b.rs", "b"), entry("a.rs", "a")]).unwrap();
        let b = Tree::new(vec![entry("a.rs", "a"), entry("src/b.rs", "b")]).unwrap();
        assert_eq!(
            a.encode(),
            b.encode(),
            "insertion order does not reach the bytes"
        );
        assert_eq!(a.hash(), b.hash());
        assert_eq!(a.entries()[0].path, "a.rs");
    }

    #[test]
    fn bad_paths_and_duplicates_are_refused_with_a_code() {
        let dup = Tree::new(vec![entry("a.rs", "a"), entry("a.rs", "b")]).unwrap_err();
        assert_eq!(dup.code(), "duplicate_path");
        for bad in ["", "a/../b", "/abs", "a//b", "a/", "."] {
            let e = Tree::new(vec![TreeEntry {
                path: bad.to_string(),
                blob: "ab".to_string(),
                bytes: 1,
                mode: Mode::Blob,
            }]);
            assert_eq!(e.unwrap_err().code(), "invalid_path", "{bad}");
        }
        let e = Tree::new(vec![TreeEntry {
            path: "a".to_string(),
            blob: String::new(),
            bytes: 0,
            mode: Mode::Blob,
        }]);
        assert_eq!(e.unwrap_err().code(), "invalid_blob");
    }

    #[test]
    fn decode_round_trips_and_refuses_foreign_bytes() {
        let tree = Tree::new(vec![
            entry("src/lib.rs", "fn main() {}"),
            TreeEntry {
                path: "run.sh".to_string(),
                blob: "abc123".to_string(),
                bytes: 9,
                mode: Mode::Exec,
            },
        ])
        .unwrap();
        let decoded = Tree::decode(&tree.encode()).expect("own bytes decode");
        assert_eq!(decoded, tree);
        assert!(Tree::decode(b"not a tree").is_none());
        assert!(
            Tree::decode(b"IOTATREE1\nf\t1\tzz\ta\n").is_none(),
            "bad hash is refused"
        );
    }

    #[test]
    fn under_matches_on_a_path_boundary() {
        let tree = Tree::new(vec![
            entry("src/a.rs", "a"),
            entry("src2/b.rs", "b"),
            entry("src/deep/c.rs", "c"),
        ])
        .unwrap();
        let names: Vec<&str> = tree.under("src").iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, vec!["src/a.rs", "src/deep/c.rs"]);
        assert_eq!(tree.under("").len(), 3);
        assert_eq!(tree.directories(), vec!["src", "src/deep", "src2"]);
    }

    #[test]
    fn a_tree_commit_checkouts_a_path_and_dedupes_blobs() {
        let mut lake = Lorelake::new(1, 1024, 4096);
        let body = b"pub struct PostingIndex;\n";
        let tree = Tree::new(vec![
            TreeEntry {
                path: "src/lib.rs".to_string(),
                blob: content_hash_hex(body),
                bytes: body.len(),
                mode: Mode::Blob,
            },
            entry("README.md", "# iotadb\n"),
        ])
        .unwrap();
        let blobs: Vec<(&str, &[u8])> = vec![
            ("src/lib.rs", body.as_slice()),
            ("README.md", b"# iotadb\n".as_slice()),
        ];
        let tree_hash = lake.put_tree(&tree, &blobs);
        assert_eq!(
            tree_hash,
            tree.hash(),
            "put_tree stores the blobs, not a new listing"
        );
        assert_eq!(lake.chunk_count(), 3, "two blobs + one tree object");

        let v1 = lake.commit_tree("refs/heads/main", &tree, Vec::new());
        assert_eq!(
            lake.checkout_path(&v1, "src/lib.rs").as_deref(),
            Some(body.as_slice())
        );
        assert_eq!(lake.checkout_path(&v1, "nope"), None);
        assert_eq!(
            lake.blob_at(&v1, "README.md"),
            Some(entry("README.md", "# iotadb\n").blob)
        );
        assert_eq!(lake.ls(&v1, "src").unwrap().len(), 1);

        // The same worktree committed again writes nothing new: blobs and listing are addresses.
        let again = lake.commit_tree("refs/heads/main", &tree, vec![v1.clone()]);
        assert_eq!(lake.chunk_count(), 3);
        assert_ne!(
            again, v1,
            "a new parent is a new version, even with identical content"
        );

        // A second version that deletes a file, so the history says when the path disappeared.
        let smaller = Tree::new(vec![entry("README.md", "# iotadb\n")]).unwrap();
        let v2 = lake.commit_tree("refs/heads/main", &smaller, vec![again.clone()]);
        let history = lake.history_of_path(&v2, "src/lib.rs");
        let blobs_seen: Vec<bool> = history.iter().map(|(_, b)| b.is_some()).collect();
        assert_eq!(
            blobs_seen,
            vec![false, true, true],
            "absent, then present, then present"
        );
    }

    #[test]
    fn a_plain_commit_is_not_read_as_a_tree() {
        let mut lake = Lorelake::new(1, 1024, 4096);
        let hash = lake.commit("refs/heads/docs", b"just some bytes\n");
        assert!(lake.tree_at(&hash).is_none());
        assert!(lake.checkout_path(&hash, "any").is_none());
        assert_eq!(
            lake.checkout(&hash).as_deref(),
            Some(b"just some bytes\n".as_slice())
        );
    }
}

/// Accounting for one verified snapshot hydration. Counts payload objects and bytes,
/// not transport retries or billing operations.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct HydrationReceipt {
    pub local_objects: usize,
    pub peer_objects: usize,
    pub origin_objects: usize,
    pub fetched_bytes: usize,
}

#[cfg(feature = "native")]
impl Lorelake {
    /// Hydrate the canonical tree and all of its unique file objects into the existing
    /// content store. The requested version must already be authorized and registered.
    /// Neither a peer advertisement nor a successful transfer changes a ref.
    ///
    /// The transport must independently cap response bodies before allocating and must
    /// enforce the caller's scope; these limits also constrain the verified object set.
    /// Local entries are reverified; corrupt responses leave no corrupt object registered.
    pub async fn peer_fetch_tree<P, E, FP, FE>(
        &mut self,
        version_hash: &str,
        base: &str,
        max_object: usize,
        max_total: usize,
        peer: P,
        origin: E,
    ) -> crate::Result<HydrationReceipt>
    where
        P: Fn(String) -> FP,
        E: Fn(String) -> FE,
        FP: std::future::Future<Output = crate::Result<Vec<u8>>>,
        FE: std::future::Future<Output = crate::Result<Vec<u8>>>,
    {
        use crate::peer_delivery;
        let v = self
            .get_version(version_hash)
            .filter(|v| v.chunk_hashes.len() == 1 && v.content_hash() == version_hash)
            .ok_or_else(|| crate::Error::Parse("unknown or invalid tree version".into()))?;
        let root = v.chunk_hashes[0].clone();
        peer_delivery::check_address(&root)?;
        let size = v.total_bytes;
        if size > max_object || size > max_total {
            return Err(crate::Error::Parse(
                "tree root exceeds delivery budget".into(),
            ));
        }
        let mut receipt = HydrationReceipt::default();
        let mut data = Vec::new();
        let remote_root = if self.read_chunk_into(&root, &mut data) {
            peer_delivery::verify(&root, &data, Some(size), max_object)?;
            receipt.local_objects += 1;
            false
        } else {
            let (bytes, source) =
                peer_delivery::fetch(&root, Some(size), max_object, base, &peer, &origin).await?;
            data = bytes;
            receipt.record(source, data.len());
            true
        };
        let tree = Tree::decode(&data)
            .filter(|tree| tree.encode() == data)
            .ok_or_else(|| crate::Error::Parse("noncanonical tree object".into()))?;
        let objects = peer_delivery::plan(
            tree.entries()
                .iter()
                .map(|entry| (entry.blob.as_str(), entry.bytes)),
            max_object,
            max_total - size,
        )?;
        if remote_root {
            self.put_chunk(&data);
        }
        for (hash, size) in objects {
            data.clear();
            if self.read_chunk_into(&hash, &mut data) {
                peer_delivery::verify(&hash, &data, Some(size), max_object)?;
                receipt.local_objects += 1;
            } else {
                let (bytes, source) =
                    peer_delivery::fetch(&hash, Some(size), max_object, base, &peer, &origin)
                        .await?;
                self.put_chunk(&bytes);
                receipt.record(source, bytes.len());
            }
        }
        Ok(receipt)
    }
}

#[cfg(feature = "native")]
impl HydrationReceipt {
    fn record(&mut self, source: crate::peer_delivery::Source, bytes: usize) {
        match source {
            crate::peer_delivery::Source::Peer => self.peer_objects += 1,
            crate::peer_delivery::Source::Origin => self.origin_objects += 1,
        }
        self.fetched_bytes += bytes;
    }
}

#[cfg(all(test, feature = "native"))]
mod hydration_tests {
    use super::*;
    use std::cell::Cell;
    use std::future::ready;

    #[tokio::test]
    async fn hydrate_reuses_objects_without_advancing_a_ref() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let body = b"snapshot file";
        let digest = content_hash_hex(body);
        let tree = Tree::new((0..64).map(|i| TreeEntry {
            path: format!("file-{i}"),
            blob: digest.clone(),
            bytes: body.len(),
            mode: Mode::Blob,
        }))
        .unwrap();
        let version = lake.commit_tree("snapshot", &tree, Vec::new());
        let count = Cell::new(0);
        let peer = |url: String| {
            assert!(url.ends_with(&digest));
            count.set(count.get() + 1);
            ready(Ok(body.to_vec()))
        };
        let origin = |_| ready(Err(crate::Error::Parse("unexpected origin".into())));
        let first = lake
            .peer_fetch_tree(&version, "https://authorized", 65536, 65536, &peer, &origin)
            .await
            .unwrap();
        assert_eq!(first.peer_objects, 1);
        assert_eq!(first.local_objects, 1);
        assert_eq!(first.fetched_bytes, body.len());
        let warm = lake
            .peer_fetch_tree(&version, "https://authorized", 65536, 65536, &peer, &origin)
            .await
            .unwrap();
        assert_eq!(warm.peer_objects, 0);
        assert_eq!(warm.local_objects, 2);
        assert_eq!(count.get(), 1);
        assert_eq!(
            lake.checkout_path(&version, "file-63").as_deref(),
            Some(body.as_slice())
        );
    }
}

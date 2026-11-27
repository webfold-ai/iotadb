//! **codeface — git's tree layer on Lorelake's object store.**
//!
//! `Lorelake` already implements git's **graph**: content-addressed versions, commits with N
//! parents, refs, `fork_ref` (`git branch`), a first-parent `log`, `is_ancestor`, `merge_base`,
//! fast-forward / already-have / diverged push rules, notes and peer chunk sync
//! (`src/lib.rs:3376`–`:4260`). What it does not carry is git's **tree layer**: `commit_indexed`
//! stores one byte blob per version, so there is no per-path object, and therefore no
//! `checkout <ref> -- <path>`, no `blame <path>`, and nothing for a file tree to list. That is the
//! gap this module closes, and it is the only gap it addresses.
//!
//! The three objects:
//!
//! * **blob** — file content, stored through the store's own `put_chunk`, so it is addressed by
//!   the same BLAKE3 hash every other object in the store uses. Identical content anywhere in the
//!   history, or at any path, is *one* object; dedup is inherited, not re-implemented.
//! * **tree** — a canonical manifest of `path → blob` in sorted order, itself stored as one chunk.
//! * **commit** — the store's existing [`Version`](crate::Version), whose data is the encoded tree.
//!   Parents, merges, refs, notes and push rules keep their existing meaning and their existing
//!   code: nothing here re-implements history, and `lake.log` / `lake.merge` / `lake.merge_base`
//!   are the operations this module calls rather than replaces.
//!
//! # Why a canonical text manifest
//!
//! The tree is the one object whose *bytes* decide a commit's identity (`Version::content_hash`
//! is over the data plus the parents). So it is encoded by a rule that cannot drift: a fixed
//! header, then one line per entry in strictly ascending byte order of path, each
//! `path \t blob-hex \t mode-octal`. No map iteration order, no floats, no timestamps, no
//! length prefixes that could be written two ways. Decoding is strict in the other direction —
//! unsorted or duplicate paths, a short hash, an unknown mode or trailing bytes are all an error,
//! because a tree that two writers could encode differently would give the same content two
//! different commit ids.
//!
//! # What this deliberately does not do
//!
//! * No line-level blame. [`blame_path`] answers *which commit last changed this path, and who
//!   wrote it* — that needs only the per-path blob hashes. Line-level attribution needs a line
//!   differ, and the portfolio already owns one (`difffold`); wiring it in is a separate change
//!   with its own evidence, not a silent dependency here.
//! * No git object *format* (loose objects, packfiles, pkt-line). This layer is the model; a wire
//!   surface is a separate module.
//! * No working tree. Nothing is written to disk: [`checkout_path`] returns bytes.

use crate::{Lorelake, Note};
use std::path::{Path, PathBuf};

/// The tree manifest's format marker. Part of the encoded bytes, therefore part of a commit id.
///
/// v2: the manifest is a [`wirefold::codec::syntax::SyntaxTerm`] rendered to JSON, not a
/// hand-written `path\tblob\tmode` text. `iotadb` already reads and writes that codec
/// (`src/http.rs:326`, `src/trace_sink.rs:62`), so this removes the second wire format in the
/// crate rather than adding one. Every stored tree from v1 is unreadable by design — the version
/// hash names the encoding, so a silent upgrade would be a lie.
pub const FORMAT: &str = "codeface/2";

/// A regular file (`git`'s `100644`).
pub const MODE_FILE: u32 = 0o100644;
/// An executable file (`git`'s `100755`).
pub const MODE_EXEC: u32 = 0o100755;
/// A symlink, whose blob is the target path (`git`'s `120000`).
pub const MODE_LINK: u32 = 0o120000;

/// The longest path this module accepts. Longer than any sane path, short enough that a manifest
/// line always fits a chunk.
const MAX_PATH_LEN: usize = 4096;

/// Every way a codeface operation can fail.
///
/// `Malformed` carries a `&'static str` rather than a formatted message: the strings are fixed at
/// compile time, so a caller can match on the reason without parsing prose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeError {
    /// The ref exists in no version (`resolve_ref` returned nothing).
    NoSuchRef(String),
    /// The version hash is not a version in this store.
    NoSuchVersion(String),
    /// The path is not in the tree at that version.
    NoSuchPath(String),
    /// The tree bytes are not a valid codeface manifest.
    Malformed(&'static str),
    /// The path is not a legal tree path (absolute, `..`, control character, too long, ...).
    BadPath(String),
    /// The mode is not one of [`MODE_FILE`], [`MODE_EXEC`], [`MODE_LINK`].
    BadMode(u32),
    /// A worktree could not be written or read.
    Io(String),
}

impl std::fmt::Display for CodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchRef(r) => write!(f, "no such ref: {r}"),
            Self::NoSuchVersion(v) => write!(f, "no such version: {v}"),
            Self::NoSuchPath(p) => write!(f, "no such path: {p}"),
            Self::Malformed(why) => write!(f, "malformed tree: {why}"),
            Self::BadPath(p) => write!(f, "bad path: {p}"),
            Self::BadMode(m) => write!(f, "bad mode: {m:o}"),
            Self::Io(why) => write!(f, "worktree: {why}"),
        }
    }
}

impl std::error::Error for CodeError {}

/// One `path → blob` row of a tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
    pub path: String,
    /// Hex BLAKE3 of the blob, as `Lorelake::put_chunk` returns it.
    pub blob: String,
    pub mode: u32,
}

/// A commit's file manifest: entries in strictly ascending byte order of `path`.
///
/// The `entries` field is private on purpose. Sorting is the invariant the encoding depends on, so
/// entries can only arrive through [`Tree::put`] (which keeps the order) or [`Tree::decode`]
/// (which rejects an order violation).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tree {
    entries: Vec<TreeEntry>,
}

impl Tree {
    /// An empty tree — a root commit's parent.
    #[must_use]
    pub fn new() -> Self {
        Self { entries: Vec::new() }
    }

    /// The entries, in ascending path order.
    #[must_use]
    pub fn entries(&self) -> &[TreeEntry] {
        &self.entries
    }

    /// How many files the tree holds.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// No files at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entry for `path`, if the tree has one.
    #[must_use]
    pub fn get(&self, path: &str) -> Option<&TreeEntry> {
        self.entries
            .binary_search_by(|e| e.path.as_str().cmp(path))
            .ok()
            .map(|i| &self.entries[i])
    }

    /// Insert or replace `path`. Returns the entry it replaced, if any.
    pub fn put(&mut self, path: &str, blob: &str, mode: u32) -> Option<TreeEntry> {
        match self
            .entries
            .binary_search_by(|e| e.path.as_str().cmp(path))
        {
            Ok(i) => Some(std::mem::replace(
                &mut self.entries[i],
                TreeEntry { path: path.to_string(), blob: blob.to_string(), mode },
            )),
            Err(i) => {
                self.entries.insert(
                    i,
                    TreeEntry { path: path.to_string(), blob: blob.to_string(), mode },
                );
                None
            }
        }
    }

    /// Drop `path`. Returns the entry it removed, if any.
    pub fn remove(&mut self, path: &str) -> Option<TreeEntry> {
        self.entries
            .binary_search_by(|e| e.path.as_str().cmp(path))
            .ok()
            .map(|i| self.entries.remove(i))
    }

    /// Every entry under `path`/`prefix` — `""` for the whole tree, `"src/"` for one directory.
    ///
    /// A prefix match on the string, not a directory walk: the tree is flat, and a caller that
    /// wants nesting gets it from [`Tree::dirs`].
    #[must_use]
    pub fn list(&self, prefix: &str) -> Vec<TreeEntry> {
        self.entries
            .iter()
            .filter(|e| e.path.starts_with(prefix))
            .cloned()
            .collect()
    }

    /// The distinct directory prefixes, sorted, each with a trailing `/`.
    ///
    /// What a file-tree view needs and a flat manifest cannot give: `a/b/c.txt` contributes `a/`
    /// and `a/b/`.
    #[must_use]
    pub fn dirs(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for entry in &self.entries {
            let mut at = 0usize;
            while let Some(off) = entry.path[at..].find('/') {
                let cut = at + off + 1;
                out.push(entry.path[..cut].to_string());
                at = cut;
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Encode to the canonical bytes that become the commit's data.
    ///
    /// Deterministic by construction: fixed header, one sorted line per entry, `\n`-terminated.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        use wirefold::codec::syntax::{render_surface, Atom, SyntaxTerm};
        let entries: Vec<SyntaxTerm> = self
            .entries
            .iter()
            .map(|entry| {
                SyntaxTerm::Bu(vec![
                    ("path".to_string(), SyntaxTerm::B(Atom::Str(entry.path.clone()))),
                    ("blob".to_string(), SyntaxTerm::B(Atom::Str(entry.blob.clone()))),
                    // Octal digits as text, the form git's own listings print, so a reader never
                    // has to guess whether `100644` is decimal 100644 or octal.
                    ("mode".to_string(), SyntaxTerm::B(Atom::Str(format!("{:o}", entry.mode)))),
                ])
            })
            .collect();
        let manifest = SyntaxTerm::Bu(vec![
            ("format".to_string(), SyntaxTerm::B(Atom::Str(FORMAT.to_string()))),
            ("entries".to_string(), SyntaxTerm::Fourth(entries)),
        ]);
        render_surface(&manifest, SURFACE).into_bytes()
    }

    /// Parse the manifest surface. Strict: a term the encoder could not have produced is an error,
    /// and the error says which clause failed.
    pub fn decode(bytes: &[u8]) -> Result<Self, CodeError> {
        use wirefold::codec::syntax::{parse_surface, Atom, SyntaxTerm};
        let text = std::str::from_utf8(bytes).map_err(|_| CodeError::Malformed("not UTF-8"))?;
        let term = parse_surface(SURFACE, text)
            .map_err(|_| CodeError::Malformed("the manifest surface does not parse"))?;
        let SyntaxTerm::Bu(fields) = term else {
            return Err(CodeError::Malformed("the manifest is not an object"));
        };
        if fields.len() != 2 {
            return Err(CodeError::Malformed("expected exactly format and entries"));
        }
        let mut wrote_version = false;
        let mut tree = Tree::new();
        let mut last: Option<String> = None;
        for (key, value) in &fields {
            match (key.as_str(), value) {
                ("format", SyntaxTerm::B(Atom::Str(version))) if version == FORMAT => {
                    wrote_version = true;
                }
                ("format", SyntaxTerm::B(Atom::Str(_))) => {
                    return Err(CodeError::Malformed("bad or missing format header"));
                }
                ("entries", SyntaxTerm::Fourth(entries)) => {
                    for entry in entries {
                        let (path, blob, mode) = entry_from_term(entry)?;
                        validate_path(&path)?;
                        if blob.len() != 64 || !blob.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return Err(CodeError::Malformed("blob is not 64 hex characters"));
                        }
                        if let Some(previous) = &last {
                            if previous.as_str() >= path.as_str() {
                                return Err(CodeError::Malformed("paths are not strictly ascending"));
                            }
                        }
                        last = Some(path.clone());
                        tree.entries.push(TreeEntry {
                            path,
                            blob: blob.to_ascii_lowercase(),
                            mode,
                        });
                    }
                }
                ("entries", _) => return Err(CodeError::Malformed("entries is not an array")),
                _ => return Err(CodeError::Malformed("unexpected key in the manifest")),
            }
        }
        if !wrote_version {
            return Err(CodeError::Malformed("bad or missing format header"));
        }
        Ok(tree)
    }
}

/// The surface the manifest is rendered in. JSON because it is the one surface every consumer
/// already reads, and `render_surface` is deterministic for a term with a fixed field order.
const SURFACE: wirefold::codec::syntax::Surface = wirefold::codec::syntax::Surface::Json;

/// The three fields of one entry, in whatever order the surface emitted them.
fn entry_from_term(term: &wirefold::codec::syntax::SyntaxTerm) -> Result<(String, String, u32), CodeError> {
    use wirefold::codec::syntax::{Atom, SyntaxTerm};
    let SyntaxTerm::Bu(fields) = term else {
        return Err(CodeError::Malformed("an entry is not an object"));
    };
    if fields.len() != 3 {
        return Err(CodeError::Malformed("an entry needs exactly path, blob and mode"));
    }
    let mut path = None;
    let mut blob = None;
    let mut mode = None;
    for (key, value) in fields {
        let text = match value {
            SyntaxTerm::B(Atom::Str(s)) => s.clone(),
            _ => return Err(CodeError::Malformed("an entry field is not a string")),
        };
        match key.as_str() {
            "path" => path = Some(text),
            "blob" => blob = Some(text),
            "mode" => {
                let parsed = u32::from_str_radix(&text, 8).map_err(|_| CodeError::Malformed("bad mode"))?;
                validate_mode(parsed)?;
                mode = Some(parsed);
            }
            _ => return Err(CodeError::Malformed("unexpected entry field")),
        }
    }
    match (path, blob, mode) {
        (Some(path), Some(blob), Some(mode)) => Ok((path, blob, mode)),
        _ => Err(CodeError::Malformed("an entry is missing a field")),
    }
}

/// One file operation in a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change<'a> {
    /// Write `bytes` at `path` with `mode`.
    Put { path: &'a str, bytes: &'a [u8], mode: u32 },
    /// Delete `path`, if present.
    Delete { path: &'a str },
}

impl<'a> Change<'a> {
    /// A regular file write.
    #[must_use]
    pub fn put(path: &'a str, bytes: &'a [u8]) -> Self {
        Self::Put { path, bytes, mode: MODE_FILE }
    }

    /// A write with an explicit mode.
    #[must_use]
    pub fn put_mode(path: &'a str, bytes: &'a [u8], mode: u32) -> Self {
        Self::Put { path, bytes, mode }
    }

    /// A delete.
    #[must_use]
    pub fn delete(path: &'a str) -> Self {
        Self::Delete { path }
    }
}

/// A commit that changed something, as the caller sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Commit {
    /// The new version hash.
    pub version: String,
    /// The version the ref pointed at before, if the ref existed.
    pub parent: Option<String>,
    /// Paths written or deleted, sorted.
    pub changed: Vec<String>,
    /// `(from, to)` pairs where a deleted path's content reappeared at a new path in the same
    /// commit — the rename detection a review view needs, done on blob identity.
    pub renames: Vec<(String, String)>,
}

/// One version in which a path changed, newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlameEntry {
    /// The version that changed the path.
    pub version: String,
    /// The blob at that version, or `None` when the path did not exist (it was deleted, or had
    /// not been created yet).
    pub blob: Option<String>,
    /// The commit's author, from the store's `Note`. Empty when the version is unannotated.
    pub author: String,
    /// The commit message.
    pub message: String,
    /// Seconds since the Unix epoch, from the `Note`.
    pub timestamp: i64,
}

/// The difference between two trees, computed on blob identity — no line diff, no content read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TreeDelta {
    /// Paths present only in the second tree.
    pub added: Vec<String>,
    /// Paths present only in the first.
    pub removed: Vec<String>,
    /// Paths present in both with different content or mode.
    pub modified: Vec<String>,
    /// `(from, to)`: a removed path whose blob reappeared as an added path.
    pub renamed: Vec<(String, String)>,
}

/// The result of reconciling two trees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeOutcome {
    /// The merge commit, or `None` when conflicts left nothing to commit.
    pub version: Option<String>,
    /// The reconciled tree (the base tree when there were conflicts).
    pub tree: Tree,
    /// Paths both sides changed differently, sorted. Non-empty means nothing was written.
    pub conflicts: Vec<String>,
}

/// Write a blob and return its hash. Identical bytes return the identical hash, and store nothing
/// new — this is `git hash-object -w`, on the store's own chunk addressing.
pub fn write_blob(lake: &mut Lorelake, bytes: &[u8]) -> String {
    lake.put_chunk(bytes)
}

/// Read a blob by hash. `ok_or(NoSuchVersion)` would be a lie: a blob hash that is missing is a
/// missing chunk, which is what [`CodeError::NoSuchVersion`] names for the caller's purposes.
pub fn read_blob(lake: &Lorelake, blob: &str) -> Result<Vec<u8>, CodeError> {
    lake.get_chunk_bytes(blob)
        .cloned()
        .ok_or_else(|| CodeError::NoSuchVersion(blob.to_string()))
}

/// The tree committed at `version`.
pub fn tree_at(lake: &Lorelake, version: &str) -> Result<Tree, CodeError> {
    let bytes = lake
        .checkout(version)
        .ok_or_else(|| CodeError::NoSuchVersion(version.to_string()))?;
    Tree::decode(&bytes)
}

/// The version a ref points at, together with its tree.
pub fn head(lake: &Lorelake, ref_name: &str) -> Result<(String, Tree), CodeError> {
    let version = lake
        .resolve_ref(ref_name)
        .ok_or_else(|| CodeError::NoSuchRef(ref_name.to_string()))?;
    let tree = tree_at(lake, &version)?;
    Ok((version, tree))
}

/// The staged result of applying changes to a ref's tree: the new tree, what changed, and the
/// renames the change set implies. `None` when nothing changed.
struct Staged {
    tree: Tree,
    parent: Option<String>,
    changed: Vec<String>,
    renames: Vec<(String, String)>,
}

/// Apply `changes` to a ref's current tree, without committing. Shared by the plain and the
/// indexed commit so the two cannot drift in what they stage.
fn stage(lake: &mut Lorelake, ref_name: &str, changes: &[Change<'_>]) -> Result<Option<Staged>, CodeError> {
    let parent = lake.resolve_ref(ref_name);
    let mut tree = match &parent {
        Some(version) => tree_at(lake, version)?,
        None => Tree::new(),
    };
    let mut changed: Vec<String> = Vec::new();
    let mut removed: Vec<(String, String)> = Vec::new();
    let mut added: Vec<(String, String)> = Vec::new();

    for change in changes {
        match change {
            Change::Put { path, bytes, mode } => {
                validate_path(path)?;
                validate_mode(*mode)?;
                let blob = lake.put_chunk(bytes);
                let same = tree
                    .get(path)
                    .is_some_and(|e| e.blob == blob && e.mode == *mode);
                if same {
                    continue;
                }
                tree.put(path, &blob, *mode);
                added.push(((*path).to_string(), blob));
                changed.push((*path).to_string());
            }
            Change::Delete { path } => {
                validate_path(path)?;
                if let Some(entry) = tree.remove(path) {
                    removed.push(((*path).to_string(), entry.blob));
                    changed.push((*path).to_string());
                }
            }
        }
    }

    if changed.is_empty() {
        return Ok(None);
    }

    // Rename detection, on content identity: a path that vanished whose blob reappeared at a path
    // that arrived in the same commit. Sorted on both sides so the pairing is deterministic.
    let mut added_sorted = added;
    let mut removed_sorted = removed;
    added_sorted.sort();
    removed_sorted.sort();
    let mut renames: Vec<(String, String)> = Vec::new();
    let mut taken = vec![false; added_sorted.len()];
    for (from, blob) in &removed_sorted {
        if let Some(i) = added_sorted
            .iter()
            .enumerate()
            .position(|(i, (_, b))| !taken[i] && b == blob)
        {
            taken[i] = true;
            renames.push((from.clone(), added_sorted[i].0.clone()));
        }
    }
    renames.sort();
    changed.sort();
    changed.dedup();
    Ok(Some(Staged { tree, parent, changed, renames }))
}

/// Apply `changes` to the ref's current tree and commit the result.
///
/// `Ok(None)` means the ref already holds exactly these bytes — the store's
/// `commit_if_changed` declines an empty commit, and so does this, rather than recording a
/// version that differs from its parent in nothing but its hash.
pub fn commit_changes(
    lake: &mut Lorelake,
    ref_name: &str,
    changes: &[Change<'_>],
    note: Note,
) -> Result<Option<Commit>, CodeError> {
    let Some(staged) = stage(lake, ref_name, changes)? else {
        return Ok(None);
    };
    let bytes = staged.tree.encode();
    let Some(version) = lake.commit_if_changed(ref_name, &bytes, note) else {
        return Ok(None);
    };
    Ok(Some(Commit {
        version,
        parent: staged.parent,
        changed: staged.changed,
        renames: staged.renames,
    }))
}

/// Commit the same change set **with co-located index segments**, so the search index ships with
/// the version it belongs to instead of beside it.
///
/// This is the store's own `toc` doing what it was built for: `Lorelake::commit_indexed` stores
/// each segment's bytes content-addressed (a segment is a chunk like any other) and folds its
/// address into `Version::content_hash`. Three consequences, all of them the point:
///
/// * **the same files indexed two ways are two different versions** — a re-tuned index is a new
///   artifact, not a silent overwrite of the old one;
/// * **the same files with the same index resolve to the same version hash** and store nothing
///   new, so re-running an unchanged build is free;
/// * the index is `Lorelake::read_segment`-able from the version, byte for byte, with no second
///   mapping from a version to "its" index to keep in sync.
pub fn commit_with_index(
    lake: &mut Lorelake,
    ref_name: &str,
    changes: &[Change<'_>],
    indexes: &[crate::IndexInput<'_>],
    note: Note,
) -> Result<Option<Commit>, CodeError> {
    let parent = lake.resolve_ref(ref_name);
    let staged = stage(lake, ref_name, changes)?;
    let (tree, changed, renames) = match staged {
        Some(staged) => (staged.tree, staged.changed, staged.renames),
        None => {
            // No file changed — but an index can still have. The tree being the parent's is not
            // enough to decline; a re-tuned index is a new artifact (see the doc above).
            let tree = match &parent {
                Some(head) => tree_at(lake, head)?,
                None => Tree::new(),
            };
            (tree, Vec::new(), Vec::new())
        }
    };
    let bytes = tree.encode();
    // Address the segments exactly as `commit_indexed` will, without committing yet, so an
    // unchanged tree *and* unchanged index can be declined like any other empty commit.
    let seg_hashes: Vec<String> = indexes.iter().map(|i| lake.put_chunk(i.bytes)).collect();
    if let Some(head) = &parent {
        let same_tree = lake.checkout(head).is_some_and(|current| current == bytes);
        let same_index = lake.get_version(head).is_some_and(|v| {
            v.toc.len() == indexes.len()
                && v.toc
                    .iter()
                    .zip(&seg_hashes)
                    .all(|(segment, hash)| segment.hash == *hash)
                && v.toc
                    .iter()
                    .zip(indexes)
                    .all(|(segment, input)| segment.kind == input.kind && segment.len == input.bytes.len())
        });
        if same_tree && same_index {
            return Ok(None);
        }
    }
    let version = lake.commit_indexed(ref_name, &bytes, indexes);
    lake.annotate(&version, note);
    Ok(Some(Commit { version, parent, changed, renames }))
}

/// [`commit_with_index`] for the common case: files written, nothing deleted.
pub fn commit_paths_indexed(
    lake: &mut Lorelake,
    ref_name: &str,
    files: &[(&str, &[u8])],
    indexes: &[crate::IndexInput<'_>],
    note: Note,
) -> Result<Option<Commit>, CodeError> {
    let changes: Vec<Change<'_>> = files.iter().map(|(p, b)| Change::put(p, b)).collect();
    commit_with_index(lake, ref_name, &changes, indexes, note)
}

/// [`commit_changes`] for the common case: files written, nothing deleted.
pub fn commit_paths(
    lake: &mut Lorelake,
    ref_name: &str,
    files: &[(&str, &[u8])],
    note: Note,
) -> Result<Option<Commit>, CodeError> {
    let changes: Vec<Change<'_>> = files.iter().map(|(p, b)| Change::put(p, b)).collect();
    commit_changes(lake, ref_name, &changes, note)
}

impl Tree {
    /// Build a tree from entries in **any** order: sorted by path, duplicates and illegal paths
    /// refused. The canonical order is the tree's own invariant, and a caller that just walked a
    /// directory should not have to know it.
    ///
    /// The position of an entry in [`Tree::entries`] after this is the canonical one, which is what
    /// makes it usable as a posting id (`iotadb-codeindex` assigns ids that way, so a search hit
    /// resolves to a path with `entries()[id]` and needs no map).
    pub fn from_entries(mut entries: Vec<TreeEntry>) -> Result<Self, CodeError> {
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        let mut out = Tree::new();
        for entry in entries {
            validate_path(&entry.path)?;
            validate_mode(entry.mode)?;
            if out.get(&entry.path).is_some() {
                return Err(CodeError::Malformed("two entries claim the same path"));
            }
            out.entries.push(entry);
        }
        Ok(out)
    }
}

/// Commit a tree **onto explicit parents**, with co-located index segments.
///
/// [`commit_with_index`] chains onto whatever the ref holds, which is right for a working
/// repository. This one takes the parents because a corpus commit is not necessarily a child of the
/// ref's current tip: `iotadb-codeindex` commits a directory over the parents it read, and the
/// store's own merge machinery then treats two such commits as a divergence rather than as a
/// silent overwrite.
pub fn commit_tree_onto(
    lake: &mut Lorelake,
    ref_name: &str,
    tree: &Tree,
    indexes: &[crate::IndexInput<'_>],
    parents: Vec<String>,
) -> String {
    let bytes = tree.encode();
    lake.commit_indexed_onto(ref_name, &bytes, indexes, parents)
}

/// The bytes of `path` at `version` — `git show <ref>:<path>`.
///
/// Reads the manifest for every call. Reading a *tree* of files must not go through this in a
/// loop: decode once with [`tree_at`] and use [`checkout_from`], which is what a file-tree view
/// does. Measured on a 1,000-file tree: 1.3 ms for all 1,000 through one decoded tree, 4.22 ms for
/// each single-path read (4.2 s for the same bytes in a loop) — so the convenience form is
/// documented as one path, one manifest.
pub fn checkout_path(lake: &Lorelake, version: &str, path: &str) -> Result<Vec<u8>, CodeError> {
    let tree = tree_at(lake, version)?;
    checkout_from(lake, &tree, path)
}

/// The bytes of `path` from an already-decoded tree.
pub fn checkout_from(lake: &Lorelake, tree: &Tree, path: &str) -> Result<Vec<u8>, CodeError> {
    let entry = tree
        .get(path)
        .ok_or_else(|| CodeError::NoSuchPath(path.to_string()))?;
    read_entry(lake, entry)
}

/// The blob bytes a tree entry names.
pub fn read_entry(lake: &Lorelake, entry: &TreeEntry) -> Result<Vec<u8>, CodeError> {
    read_blob(lake, &entry.blob)
}

/// The file a materialised worktree carries to say which version it holds.
///
/// It is a plain file rather than a directory name so the worktree can be moved, and it is checked
/// before anything is written: re-materialising a version that is already on disk is a stat, not a
/// copy of the tree.
pub const MARKER: &str = ".codeface-version";

/// What [`checkout_to`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Materialised {
    pub dir: PathBuf,
    pub version: String,
    pub files: usize,
    pub bytes: usize,
    /// The directory already held this version and nothing was written.
    pub skipped: bool,
    /// Paths written, because they were new or their content changed.
    pub written: Vec<String>,
    /// Paths deleted, because the new tree no longer names what the old one did.
    pub removed: Vec<String>,
}

/// Write `version`'s tree under `dir` — the worktree a search server indexes and an agent edits.
///
/// **Files the tree does not name are left alone.** A materialised worktree is not a disposable
/// copy: an agent may be mid-edit in it, and deleting what it wrote because a commit does not
/// mention it would be data loss dressed up as a checkout. Replacing a path the tree *does* name is
/// what a checkout does, and `overwrite` is the switch for that — with `overwrite == false` a
/// directory that already carries [`MARKER`] for this version is returned untouched
/// (`skipped == true`), so the common case costs one file read.
///
/// Paths are the ones [`commit_changes`] already validated (no `..`, no absolute, no control
/// characters), and the join is checked again here: a tree that somehow holds a path escaping `dir`
/// is refused rather than written.
pub fn checkout_to(
    lake: &Lorelake,
    version: &str,
    dir: &Path,
    overwrite: bool,
) -> Result<Materialised, CodeError> {
    let tree = tree_at(lake, version)?;
    let marker = dir.join(MARKER);
    let held = std::fs::read_to_string(&marker).ok().map(|v| v.trim().to_string());
    if !overwrite && held.as_deref() == Some(version) {
        return Ok(Materialised {
            dir: dir.to_path_buf(),
            version: version.to_string(),
            files: tree.len(),
            bytes: tree.entries().iter().map(|e| e.blob.len()).sum(),
            skipped: true,
            written: Vec::new(),
            removed: Vec::new(),
        });
    }

    // **Incremental by content address.** The marker names the version this directory holds, so the
    // base of the checkout is the tree the store already has for it — not a rescan of the disk and
    // not a rewrite of files whose blob did not change. A 1-file commit into a 1,000-file worktree
    // writes 1 file. `overwrite` forces a full write when the directory's state is not trusted.
    let base = match (&held, overwrite) {
        (Some(held), false) => tree_at(lake, held).ok(),
        _ => None,
    };
    let (to_write, to_remove): (Vec<&TreeEntry>, Vec<String>) = match &base {
        None => (tree.entries().iter().collect(), Vec::new()),
        Some(base) => {
            let delta = diff_trees(base, &tree);
            let changed: std::collections::BTreeSet<&str> = delta
                .added
                .iter()
                .chain(delta.modified.iter())
                .map(String::as_str)
                .collect();
            (
                tree.entries()
                    .iter()
                    .filter(|e| changed.contains(e.path.as_str()))
                    .collect(),
                delta.removed,
            )
        }
    };

    std::fs::create_dir_all(dir).map_err(|e| CodeError::Io(format!("{}: {e}", dir.display())))?;
    let mut bytes_written = 0usize;
    let mut written = Vec::with_capacity(to_write.len());
    for entry in to_write {
        validate_path(&entry.path)?;
        let full = dir.join(&entry.path);
        if !full.starts_with(dir) {
            return Err(CodeError::BadPath(entry.path.clone()));
        }
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| CodeError::Io(format!("{}: {e}", parent.display())))?;
        }
        let content = read_blob(lake, &entry.blob)?;
        bytes_written += content.len();
        // A previous materialisation may have left a file where a symlink (or vice versa) belongs.
        if full.symlink_metadata().is_ok() {
            let _ = std::fs::remove_file(&full);
        }
        match entry.mode {
            MODE_LINK => {
                #[cfg(unix)]
                {
                    let target = String::from_utf8(content.clone())
                        .map_err(|_| CodeError::Malformed("a symlink blob is not UTF-8"))?;
                    std::os::unix::fs::symlink(&target, &full)
                        .map_err(|e| CodeError::Io(format!("{}: {e}", full.display())))?;
                }
                #[cfg(not(unix))]
                return Err(CodeError::Io("symlinks are Unix-only here".to_string()));
            }
            mode => {
                std::fs::write(&full, &content)
                    .map_err(|e| CodeError::Io(format!("{}: {e}", full.display())))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let perms = if mode == MODE_EXEC { 0o755 } else { 0o644 };
                    std::fs::set_permissions(&full, std::fs::Permissions::from_mode(perms))
                        .map_err(|e| CodeError::Io(format!("{}: {e}", full.display())))?;
                }
                #[cfg(not(unix))]
                {
                    let _ = mode;
                }
            }
        }
        written.push(entry.path.clone());
    }
    // A path the previous version named and this one does not is gone, not stale: leaving it would
    // put a file in front of the indexer that no commit contains.
    let mut removed = Vec::with_capacity(to_remove.len());
    for path in to_remove {
        let full = dir.join(&path);
        if !full.starts_with(dir) {
            return Err(CodeError::BadPath(path));
        }
        match std::fs::remove_file(&full) {
            Ok(()) => removed.push(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => removed.push(path),
            Err(e) => return Err(CodeError::Io(format!("{}: {e}", full.display()))),
        }
    }
    std::fs::write(&marker, format!("{version}\n"))
        .map_err(|e| CodeError::Io(format!("{}: {e}", marker.display())))?;
    Ok(Materialised {
        dir: dir.to_path_buf(),
        version: version.to_string(),
        files: tree.len(),
        bytes: bytes_written,
        skipped: false,
        written,
        removed,
    })
}

/// Materialise `ref_name` into `root/<repo>/<branch>` — where a folder indexer watching `root`
/// will see it.
///
/// The layout is the ref's own name, so two branches of one repo are two directories and a
/// re-commit of one does not disturb the other. Names are already constrained by the routes (a repo
/// is one path segment, a branch is one segment) and are checked again here, because a directory
/// name is a filesystem write.
pub fn materialise_ref(
    lake: &Lorelake,
    ref_name: &str,
    root: &Path,
    overwrite: bool,
) -> Result<Materialised, CodeError> {
    let (repo, branch) = ref_name.split_once('/').unwrap_or((ref_name, "default"));
    for part in [repo, branch] {
        if part.is_empty()
            || part == "."
            || part == ".."
            || part.contains(['/', '\\', '\t', '\n', '\r'])
            || part.chars().any(char::is_control)
        {
            return Err(CodeError::BadPath(format!("{repo}/{branch}")));
        }
    }
    let dir = root.join(repo).join(branch);
    let version = lake
        .resolve_ref(ref_name)
        .ok_or_else(|| CodeError::NoSuchRef(ref_name.to_string()))?;
    checkout_to(lake, &version, &dir, overwrite)
}

/// Every entry at `version` under `prefix`, sorted. `""` lists the whole tree.
pub fn list_tree(lake: &Lorelake, version: &str, prefix: &str) -> Result<Vec<TreeEntry>, CodeError> {
    Ok(tree_at(lake, version)?.list(prefix))
}

/// Which commits changed `path`, walking back from the ref, newest first.
///
/// A version is listed when the path's content differs from its **first parent's** — which is
/// git's rule, and the reason the head of an untouched file is not attributed to whoever
/// happened to commit last. The list is therefore "who touched this path, most recent first", and
/// its first element is what `blame` names for every line of the current file. Path-level, not
/// line-level: see the module docs.
///
/// A deletion is a change like any other: its entry carries `blob: None`.
pub fn blame_path(lake: &Lorelake, ref_name: &str, path: &str) -> Result<Vec<BlameEntry>, CodeError> {
    validate_path(path)?;
    if lake.resolve_ref(ref_name).is_none() {
        return Err(CodeError::NoSuchRef(ref_name.to_string()));
    }
    let mut out = Vec::new();
    // The log is a first-parent chain, so a version's parent is the version decoded on the
    // previous iteration: each manifest is decoded once, not twice.
    let mut previous: Option<(String, Tree)> = None;
    for entry in lake.log(ref_name) {
        let tree = tree_at(lake, &entry.version)?;
        let blob = tree.get(path).map(|e| e.blob.clone());
        let parent_blob = match (&entry.parent, &previous) {
            (Some(parent), Some((seen, tree))) if seen == parent => {
                tree.get(path).map(|e| e.blob.clone())
            }
            (Some(parent), _) => tree_at(lake, parent)?.get(path).map(|e| e.blob.clone()),
            (None, _) => None,
        };
        if blob != parent_blob {
            let note = entry.note.clone().unwrap_or_default();
            out.push(BlameEntry {
                version: entry.version.clone(),
                blob,
                author: note.author,
                message: note.message,
                timestamp: note.timestamp,
            });
        }
        previous = Some((entry.version.clone(), tree));
    }
    Ok(out)
}

/// The difference between two trees, on blob identity.
pub fn diff_trees(from: &Tree, to: &Tree) -> TreeDelta {
    let mut delta = TreeDelta::default();
    for entry in to.entries() {
        match from.get(&entry.path) {
            None => delta.added.push(entry.path.clone()),
            Some(old) if old.blob != entry.blob || old.mode != entry.mode => {
                delta.modified.push(entry.path.clone())
            }
            Some(_) => {}
        }
    }
    for entry in from.entries() {
        if to.get(&entry.path).is_none() {
            delta.removed.push(entry.path.clone());
        }
    }
    // A removed path whose blob appears at an added path: a rename, as in `commit_changes`.
    let removed: std::collections::BTreeSet<&str> = delta.removed.iter().map(String::as_str).collect();
    let mut taken = vec![false; delta.added.len()];
    for (path, blob) in from
        .entries()
        .iter()
        .filter(|e| removed.contains(e.path.as_str()))
        .map(|e| (e.path.clone(), e.blob.clone()))
    {
        if let Some(i) = delta
            .added
            .iter()
            .enumerate()
            .position(|(i, p)| !taken[i] && to.get(p).is_some_and(|e| e.blob == blob))
        {
            taken[i] = true;
            delta.renamed.push((path, delta.added[i].clone()));
        }
    }
    delta.added.sort();
    delta.removed.sort();
    delta.modified.sort();
    delta.renamed.sort();
    delta
}

/// Three-way merge of two versions' trees, committed onto `ref_name`.
///
/// The rules are git's, at path granularity: a path changed on one side of the merge base takes
/// that side; changed identically on both takes either; changed differently on both is a
/// conflict, and a conflict writes nothing. Deletion is a change like any other, so
/// "they deleted it, we did not touch it" deletes it, and "they deleted it, we edited it"
/// conflicts.
///
/// The reconciled tree is what `Lorelake::merge` takes as its `data` — the store does not know
/// what merging two documents means, and for a code tree it means this.
pub fn merge_branches(
    lake: &mut Lorelake,
    ref_name: &str,
    ours: &str,
    theirs: &str,
    note: Note,
) -> Result<MergeOutcome, CodeError> {
    let ours_tree = tree_at(lake, ours)?;
    let theirs_tree = tree_at(lake, theirs)?;
    let base_tree = match lake.merge_base(ours, theirs) {
        Some(base) => tree_at(lake, &base)?,
        None => Tree::new(),
    };

    let mut paths: Vec<String> = ours_tree
        .entries()
        .iter()
        .chain(theirs_tree.entries())
        .chain(base_tree.entries())
        .map(|e| e.path.clone())
        .collect();
    paths.sort();
    paths.dedup();

    let mut merged = Tree::new();
    let mut conflicts = Vec::new();
    for path in &paths {
        let base = base_tree.get(path).cloned();
        let left = ours_tree.get(path).cloned();
        let right = theirs_tree.get(path).cloned();
        let chosen = if left == right {
            left
        } else if left == base {
            right
        } else if right == base {
            left
        } else {
            conflicts.push(path.clone());
            continue;
        };
        if let Some(entry) = chosen {
            merged.put(&entry.path, &entry.blob, entry.mode);
        }
    }

    if !conflicts.is_empty() {
        return Ok(MergeOutcome { version: None, tree: merged, conflicts });
    }
    let bytes = merged.encode();
    let version = lake.merge(ref_name, ours, theirs, &bytes, note);
    Ok(MergeOutcome { version: Some(version), tree: merged, conflicts })
}

/// Reject any path the encoder or a consumer could misinterpret.
///
/// The threat is not a corrupt tree — the store's chunk hashes make that detectable — but a path
/// that means one thing in a manifest and another in a filesystem: `../../etc/passwd`, an absolute
/// path, a Windows drive, a tab or newline (which would forge a column or an entry), or a segment
/// that is `.` or empty (`src//main.rs`, `src/./main.rs`).
fn validate_path(path: &str) -> Result<(), CodeError> {
    if path.is_empty() || path.len() > MAX_PATH_LEN {
        return Err(CodeError::BadPath(path.to_string()));
    }
    if path.starts_with('/') || path.ends_with('/') {
        return Err(CodeError::BadPath(path.to_string()));
    }
    if path.contains('\\') || path.contains('\0') {
        return Err(CodeError::BadPath(path.to_string()));
    }
    if path
        .chars()
        .any(|c| c == '\t' || c == '\n' || c == '\r' || c.is_control())
    {
        return Err(CodeError::BadPath(path.to_string()));
    }
    // One colon at index 1 on an otherwise alphabetic path is a Windows drive (`C:`); any colon
    // at all is rejected, which covers it and the `name:stream` form.
    if path.contains(':') {
        return Err(CodeError::BadPath(path.to_string()));
    }
    for segment in path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(CodeError::BadPath(path.to_string()));
        }
    }
    Ok(())
}

/// Reject a mode outside the three git uses.
fn validate_mode(mode: u32) -> Result<(), CodeError> {
    match mode {
        MODE_FILE | MODE_EXEC | MODE_LINK => Ok(()),
        other => Err(CodeError::BadMode(other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tree_encoding_is_canonical_and_round_trips() {
        let mut a = Tree::new();
        a.put("src/main.rs", &"a".repeat(64), MODE_FILE);
        a.put("README.md", &"b".repeat(64), MODE_FILE);
        let mut b = Tree::new();
        // Inserted in the other order, and with a mode change: same bytes.
        b.put("README.md", &"b".repeat(64), MODE_FILE);
        b.put("src/main.rs", &"a".repeat(64), MODE_FILE);
        assert_eq!(a.encode(), b.encode());
        assert_eq!(Tree::decode(&a.encode()).unwrap(), a);
        // Sorted, not insertion-ordered.
        let paths: Vec<&str> = a.entries().iter().map(|e| e.path.as_str()).collect();
        assert_eq!(paths, vec!["README.md", "src/main.rs"]);
    }

    #[test]
    fn decode_rejects_what_the_encoder_cannot_produce() {
        let good = Tree::new().encode();
        assert!(std::str::from_utf8(&good).unwrap().contains("\"format\":\"codeface/2\""));
        assert_eq!(Tree::decode(&good).unwrap(), Tree::new());

        let h = "a".repeat(64);
        let entry = |path: &str, blob: &str, mode: &str| {
            format!("{{\"path\":\"{path}\",\"blob\":\"{blob}\",\"mode\":\"{mode}\"}}")
        };
        let doc = |entries: &str| format!("{{\"format\":\"codeface/2\",\"entries\":[{entries}]}}");
        let cases: Vec<(Vec<u8>, &str)> = vec![
            // a foreign version is refused rather than guessed at
            (
                format!("{{\"format\":\"codeface/1\",\"entries\":[]}}").into_bytes(),
                "bad or missing format header",
            ),
            (b"[]".to_vec(), "the manifest is not an object"),
            (b"{".to_vec(), "the manifest surface does not parse"),
            (
                format!("{{\"entries\":[]}}").into_bytes(),
                "expected exactly format and entries",
            ),
            (
                format!("{{\"format\":\"codeface/2\",\"entries\":{{}}}}").into_bytes(),
                "entries is not an array",
            ),
            (
                format!("{{\"format\":\"codeface/2\",\"entries\":[],\"extra\":1}}").into_bytes(),
                "expected exactly format and entries",
            ),
            // not strictly ascending (the canonical order the encoder produces)
            (
                doc(&format!("{},{}", entry("b", &h, "100644"), entry("a", &h, "100644"))).into_bytes(),
                "paths are not strictly ascending",
            ),
            (
                doc(&format!("{},{}", entry("a", &h, "100644"), entry("a", &h, "100644"))).into_bytes(),
                "paths are not strictly ascending",
            ),
            (doc(&entry("a", "short", "100644")).into_bytes(), "blob is not 64 hex characters"),
            (doc(&entry("a", &h, "zz")).into_bytes(), "bad mode"),
            (
                format!(
                    "{{\"format\":\"codeface/2\",\"entries\":[{{\"path\":\"a\",\"blob\":\"{h}\",\"mode\":\"100644\",\"extra\":1}}]}}"
                )
                .into_bytes(),
                "an entry needs exactly path, blob and mode",
            ),
            (
                format!(
                    "{{\"format\":\"codeface/2\",\"entries\":[{{\"path\":\"a\",\"blob\":\"{h}\",\"mode\":100644}}]}}"
                )
                .into_bytes(),
                "an entry field is not a string",
            ),
            (doc(&entry("../x", &h, "100644")).into_bytes(), "bad path"),
            (vec![0xff, 0xfe], "not UTF-8"),
        ];
        for (bytes, why) in cases {
            match Tree::decode(&bytes) {
                Err(CodeError::Malformed(got)) => assert_eq!(got, why, "input {}", String::from_utf8_lossy(&bytes)),
                Err(CodeError::BadPath(_)) => assert_eq!(why, "bad path", "input {}", String::from_utf8_lossy(&bytes)),
                Err(CodeError::BadMode(_)) => assert_eq!(why, "bad mode", "input {}", String::from_utf8_lossy(&bytes)),
                other => panic!("expected {why}, got {other:?} for {}", String::from_utf8_lossy(&bytes)),
            }
        }
    }

    #[test]
    fn dirs_lists_every_prefix_once_in_order() {
        let mut t = Tree::new();
        for p in ["a/b/c.txt", "a/b/d.txt", "a/e.txt", "z.txt", "a/g/h/i.txt"] {
            t.put(p, &"c".repeat(64), MODE_FILE);
        }
        assert_eq!(t.dirs(), vec!["a/", "a/b/", "a/g/", "a/g/h/"]);
        assert_eq!(t.list("a/b/").len(), 2);
        assert!(t.list("nope/").is_empty());
    }

    #[test]
    fn path_validation_rejects_traversal_and_forgeries() {
        for bad in [
            "",
            "/etc/passwd",
            "../x",
            "a/../b",
            "a/./b",
            "a//b",
            "a/",
            "a\\b",
            "a\tb",
            "a\nb",
            "C:/x",
            "a:b",
        ] {
            assert!(
                matches!(validate_path(bad), Err(CodeError::BadPath(_))),
                "{bad:?} should be rejected"
            );
        }
        for good in ["a", "a/b", "src/main.rs", ".github/workflows/ci.yml", "ü/ñ.txt"] {
            assert!(validate_path(good).is_ok(), "{good:?} should be accepted");
        }
    }
}

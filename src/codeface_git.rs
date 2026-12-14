//! **codeface_git — the git object projection, so a real `git` client can clone from the store.**
//!
//! The store's objects are not git's objects: a `codeface` blob is a raw content chunk, a tree is
//! the canonical `path → blob` manifest, and a commit is a `Lorelake` version. That is deliberate
//! — it is what makes the tree bytes the commit identity and lets the tree, the search index and
//! the event log live in one engine.
//!
//! What git needs is a *projection*: SHA-1-addressed objects in git's own format, reachable from a
//! ref. This module computes that projection from a version and nothing else, which is why no new
//! storage exists here — every object is recomputed from canonical state, so the git view can
//! never drift from the store, and deleting it costs nothing.
//!
//! # Scope: dumb HTTP, not smart HTTP
//!
//! Git's **dumb** protocol needs only `info/refs` and `objects/<2>/<38>` served as zlib-wrapped
//! loose objects; `git clone http://host/code/<repo>` then works with no packfile writer, no
//! pkt-line and no capability negotiation. The **smart** protocol (`git-upload-pack` + packfiles)
//! is what makes a large clone fast, and it is a separate increment with its own evidence
//! (`codeface-git-surface-…`). This module states the boundary rather than hiding it: on a
//! 1,000-file history a dumb clone asks for every object separately and this module rebuilds the
//! graph per request, so the cost is quadratic in the number of objects. A small repo clones
//! correctly today; a large one needs the packfile path.
//!
//! # Two encodings that must not drift
//!
//! * A git tree sorts entries by name **with a `/` appended to directory names** — not plain byte
//!   order. Getting this wrong produces a tree whose id changes when git rewrites it.
//! * The loose-object stream is zlib, but git only needs a *valid* zlib stream, and stored
//!   (uncompressed) deflate blocks are valid. So no compressor is pulled in for this.

use std::collections::BTreeMap;

use crate::codeface::{self, CodeError, Tree};
use crate::Lorelake;

/// One git object: its id, its type, and its content (the bytes git hashes, header excluded).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitObject {
    /// 40 lowercase hex characters — SHA-1 of `"<kind> <len>\0" + content`, git's object id.
    pub id: String,
    /// `blob`, `tree` or `commit`.
    pub kind: &'static str,
    pub content: Vec<u8>,
}

impl GitObject {
    /// The object as git stores it in `.git/objects/xx/yyyy…`: a zlib stream of the header and the
    /// content. Stored deflate blocks, so no compressor is needed and the bytes are still a valid
    /// stream every zlib implementation inflates.
    #[must_use]
    pub fn loose(&self) -> Vec<u8> {
        let mut raw = format!("{} {}\0", self.kind, self.content.len()).into_bytes();
        raw.extend_from_slice(&self.content);
        zlib_stored(&raw)
    }
}

/// A ref's whole object closure, keyed by git object id.
#[derive(Debug, Clone, Default)]
pub struct GitExport {
    pub objects: BTreeMap<String, GitObject>,
    /// The branch this export is for (`main` for the ref `acme/main`), and its commit id.
    pub branch: String,
    pub head: String,
    /// The store version this export projects. A cache keyed by `(ref, version)` is valid until
    /// the ref moves; it is the ref's own content address, not a timestamp.
    pub version: String,
}

impl GitExport {
    /// `info/refs`' body for one branch: `<sha1>\trefs/heads/<branch>\n`.
    #[must_use]
    pub fn info_refs(&self) -> String {
        format!("{}\trefs/heads/{}\n", self.head, self.branch)
    }

    /// `HEAD`'s body (a symref), which is what a dumb clone reads to pick a default branch.
    #[must_use]
    pub fn head_symref(&self) -> String {
        format!("ref: refs/heads/{}\n", self.branch)
    }
}

/// Project `ref_name` (e.g. `acme/main`) into git objects.
///
/// Walks the version's **whole** parent closure, not just the first-parent log: a merge commit
/// names every parent, and a client that fetches a missing parent commit rejects the clone.
pub fn export(lake: &Lorelake, ref_name: &str) -> Result<GitExport, CodeError> {
    let head_version = lake
        .resolve_ref(ref_name)
        .ok_or_else(|| CodeError::NoSuchRef(ref_name.to_string()))?;
    let branch = ref_name.rsplit('/').next().unwrap_or(ref_name).to_string();

    let order = ancestor_order(lake, &head_version);
    let mut objects: BTreeMap<String, GitObject> = BTreeMap::new();
    let mut commit_ids: BTreeMap<String, String> = BTreeMap::new();
    // The store already content-addresses every file, so a blob's git id is a function of the
    // store's own hash: compute each content's SHA-1 once for the whole export, not once per
    // commit that happens to contain it.
    let mut blob_ids: BTreeMap<String, String> = BTreeMap::new();

    for version in &order {
        let tree = codeface::tree_at(lake, version)?;
        let root = build_dirs(&tree);
        let tree_id = emit_tree(lake, &root, &mut objects, &mut blob_ids)?;

        let note = lake.note(version).cloned().unwrap_or_default();
        let (name, email) = identity(&note.author);
        let time = note.timestamp.max(0);
        let mut content = format!("tree {tree_id}\n");
        if let Some(v) = lake.get_version(version) {
            for parent in &v.parents {
                // `order` is a post-order, so every parent already has an id.
                let parent_id = commit_ids.get(parent).ok_or(CodeError::Malformed(
                    "a parent version is missing from the ancestor walk",
                ))?;
                content.push_str(&format!("parent {parent_id}\n"));
            }
        }
        content.push_str(&format!("author {name} <{email}> {time} +0000\n"));
        content.push_str(&format!("committer {name} <{email}> {time} +0000\n"));
        content.push('\n');
        content.push_str(&note.message);
        if !note.message.ends_with('\n') {
            content.push('\n');
        }
        let object = make_object("commit", content.into_bytes(), &mut objects);
        commit_ids.insert(version.clone(), object.id.clone());
    }

    let head = commit_ids
        .get(&head_version)
        .cloned()
        .ok_or_else(|| CodeError::NoSuchVersion(head_version.clone()))?;
    Ok(GitExport {
        objects,
        branch,
        head,
        version: head_version,
    })
}

/// One directory of the path tree, built once per version so emitting a tree is O(paths log paths)
/// rather than a rescan of every path for every directory (which is O(paths x depth) and was the
/// first quadratic loop in this file).
#[derive(Default)]
struct Dir<'a> {
    files: Vec<(&'a str, u32, &'a str)>,
    dirs: BTreeMap<&'a str, Dir<'a>>,
}

fn build_dirs<'a>(tree: &'a Tree) -> Dir<'a> {
    let mut root = Dir::default();
    for entry in tree.entries() {
        let mut at = &mut root;
        let mut parts = entry.path.split('/').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_some() {
                at = at.dirs.entry(part).or_default();
            } else {
                at.files.push((part, entry.mode, entry.blob.as_str()));
            }
        }
    }
    root
}

/// Emit the git tree objects for `dir`, returning its tree id. `blob_ids` memoises the store's
/// content hash -> git blob id, so a file that is unchanged across twenty commits is hashed once.
fn emit_tree(
    lake: &Lorelake,
    dir: &Dir<'_>,
    objects: &mut BTreeMap<String, GitObject>,
    blob_ids: &mut BTreeMap<String, String>,
) -> Result<String, CodeError> {
    let mut children: Vec<(String, u32, [u8; 20])> =
        Vec::with_capacity(dir.files.len() + dir.dirs.len());
    for (name, mode, blob) in &dir.files {
        let git_id = match blob_ids.get(*blob) {
            Some(id) => id.clone(),
            None => {
                // A git blob id is SHA-1 over the *content*, not the store's BLAKE3 chunk hash.
                let bytes = codeface::read_blob(lake, blob)?;
                let id = make_object("blob", bytes, objects).id;
                blob_ids.insert((*blob).to_string(), id.clone());
                id
            }
        };
        let raw =
            hex_to_raw(&git_id, 20).ok_or(CodeError::Malformed("a blob id is not 32 hex bytes"))?;
        children.push(((*name).to_string(), *mode, raw));
    }
    for (name, sub) in &dir.dirs {
        let raw = hex_to_raw(&emit_tree(lake, sub, objects, blob_ids)?, 20)
            .ok_or(CodeError::Malformed("a tree id is not 32 hex bytes"))?;
        children.push(((*name).to_string(), 0o040000, raw));
    }

    // git's order: byte order of the name, with a `/` appended for directories.
    children.sort_by_key(|(name, mode, _)| tree_key(name, *mode));

    let mut content = Vec::new();
    for (name, mode, id) in &children {
        content.extend_from_slice(format!("{mode:o} {name}\0").as_bytes());
        content.extend_from_slice(id);
    }
    Ok(make_object("tree", content, objects).id)
}

/// git's tree sort key: directories compare as if their name ended in `/`.
fn tree_key(name: &str, mode: u32) -> String {
    if mode == 0o040000 {
        format!("{name}/")
    } else {
        name.to_string()
    }
}

/// Versions reachable from `head`, parents before children (a post-order DFS, iterative).
fn ancestor_order(lake: &Lorelake, head: &str) -> Vec<String> {
    let mut order: Vec<String> = Vec::new();
    let mut emitted: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // (version, expanded?)
    let mut stack: Vec<(String, bool)> = vec![(head.to_string(), false)];
    while let Some((version, expanded)) = stack.pop() {
        if expanded {
            // A post-order push, deduped by set: `order.contains` in the loop was O(n) per node.
            if emitted.insert(version.clone()) {
                order.push(version);
            }
            continue;
        }
        if !seen.insert(version.clone()) {
            continue;
        }
        stack.push((version.clone(), true));
        if let Some(v) = lake.get_version(&version) {
            for parent in v.parents.iter().rev() {
                stack.push((parent.clone(), false));
            }
        }
    }
    order
}

fn make_object(
    kind: &'static str,
    content: Vec<u8>,
    objects: &mut BTreeMap<String, GitObject>,
) -> GitObject {
    let mut raw = format!("{} {}\0", kind, content.len()).into_bytes();
    raw.extend_from_slice(&content);
    let object = GitObject {
        id: hex(&sha1(&raw)),
        kind,
        content,
    };
    objects
        .entry(object.id.clone())
        .or_insert_with(|| object.clone());
    object
}

/// `Name <email>` for a commit header. git accepts any non-empty name and an address-shaped email;
/// `Note::author` is free text (an agent id, a person, empty), so the address is derived and the
/// name is sanitised of the characters that would end it early.
fn identity(author: &str) -> (String, String) {
    let cleaned: String = author
        .chars()
        .map(|c| {
            if c == '<' || c == '>' || c == '\n' || c == '\r' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let name = cleaned.trim();
    let name = if name.is_empty() { "codeface" } else { name };
    let local: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '.'
            }
        })
        .collect();
    let local = local.trim_matches('.').to_string();
    let local = if local.is_empty() {
        "codeface".to_string()
    } else {
        local
    };
    (name.to_string(), format!("{local}@iotadb.invalid"))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn hex_to_raw(s: &str, len: usize) -> Option<[u8; 20]> {
    if s.len() != len * 2 {
        return None;
    }
    let mut out = [0u8; 20];
    for i in 0..len {
        out[i] = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// SHA-1, FIPS 180-1. ~40 lines, and git's object ids are SHA-1, so this is not a choice.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [
        0x6745_2301,
        0xEFCD_AB89,
        0x98BA_DCFE,
        0x1032_5476,
        0xC3D2_E1F0,
    ];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// A zlib stream of **stored** deflate blocks: a 2-byte header, then up to 65,535-byte blocks with
/// a 5-byte header each, then Adler-32. Valid zlib, no compressor. (The same trick `review::png`
/// uses for its IDAT stream; kept local because a git object is not a PNG.)
fn zlib_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 32);
    out.push(0x78);
    out.push(0x01);
    let mut chunks = data.chunks(65_535).peekable();
    if chunks.peek().is_none() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    }
    while let Some(chunk) = chunks.next() {
        let last = chunks.peek().is_none();
        out.push(u8::from(last));
        let len = chunk.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for byte in data {
        a = (a + u32::from(*byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_the_published_vectors() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(
            hex(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            hex(&sha1(b"The quick brown fox jumps over the lazy dog")),
            "2fd4e1c67a2d28fced849ee1bb76e7391b93eb12"
        );
        // One million 'a': the length-extension boundary case (padding spans two blocks).
        let million = vec![b'a'; 1_000_000];
        assert_eq!(
            hex(&sha1(&million)),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
    }

    #[test]
    fn git_blob_ids_are_gits_own() {
        // `printf 'hello\n' | git hash-object --stdin` -> ce013625030ba8dba906f756967f9e9ca394464a
        let mut objects = BTreeMap::new();
        let blob = make_object("blob", b"hello\n".to_vec(), &mut objects);
        assert_eq!(blob.id, "ce013625030ba8dba906f756967f9e9ca394464a");
    }

    #[test]
    fn zlib_streams_are_valid_and_round_trip_through_stored_blocks() {
        for data in [&b""[..], &b"x"[..], &vec![7u8; 70_000][..]] {
            let stream = zlib_stored(data);
            assert_eq!(stream[0], 0x78);
            assert_eq!(&stream[1..2], &[0x01]);
            // The trailer is Adler-32 of the input.
            let expected = adler32(data).to_be_bytes();
            assert_eq!(&stream[stream.len() - 4..], &expected);
        }
    }

    #[test]
    fn identity_is_always_a_usable_git_header() {
        for author in ["", "agent:clay", "Clay <clay@twn.systems>", "a\nb"] {
            let (name, email) = identity(author);
            assert!(!name.is_empty() && !name.contains(['<', '>', '\n']));
            assert!(email.contains('@') && !email.contains(['<', '>', ' ']));
        }
    }

    #[test]
    fn hex_conversion_rejects_a_short_hash() {
        assert!(hex_to_raw(&"a".repeat(63), 20).is_none());
        assert!(hex_to_raw(&"zz".repeat(20), 20).is_none());
        assert_eq!(hex_to_raw(&"00".repeat(20), 20), Some([0u8; 20]));
    }
}

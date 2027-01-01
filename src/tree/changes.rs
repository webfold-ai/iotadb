//! In-memory overlay for one pinned Lorelake tree. Staging only stores
//! changed blobs. Publication emits one compatible full tree per batch.
pub mod projection;
pub mod tracked;
use super::*;
use std::collections::BTreeMap;

#[derive(Debug, PartialEq, Eq)]
pub enum ChangeError {
    Stale,
    DamagedBase,
    BadPath,
    MissingBlob,
    PathConflict,
    IndexedBase,
}

/// Owns one validated baseline. Scoped to one writer and one ref.
pub struct TreeChanges {
    name: String,
    parent: String,
    base: Tree,
    edits: BTreeMap<String, Option<TreeEntry>>,
}
impl TreeChanges {
    /// Latest staged state, including tombstones.
    pub fn get(&self, path: &str) -> Option<&TreeEntry> {
        match self.edits.get(path) {
            Some(change) => change.as_ref(),
            None => self.base.get(path),
        }
    }
    /// Sorted net changes for invalidation of derived inputs.
    pub fn changed_paths(&self) -> impl Iterator<Item = &str> {
        self.edits.keys().map(String::as_str)
    }
    fn edit(&mut self, path: &str, entry: Option<TreeEntry>) -> Result<(), ChangeError> {
        if !is_valid_path(path) || path.contains(['\r', '\n']) {
            return Err(ChangeError::BadPath);
        }
        if self.base.get(path) == entry.as_ref() {
            self.edits.remove(path);
        } else {
            self.edits.insert(path.to_owned(), entry);
        }
        Ok(())
    }
    pub fn remove(&mut self, path: &str) -> Result<(), ChangeError> {
        self.edit(path, None)
    }
    /// Stage an immutable blob. An abandoned changeset may leave unreferenced
    /// chunks which normal reachability collection can reclaim.
    pub fn put(
        &mut self,
        lake: &mut Lorelake,
        path: &str,
        bytes: &[u8],
        mode: Mode,
    ) -> Result<(), ChangeError> {
        if !is_valid_path(path) || path.contains(['\r', '\n']) {
            return Err(ChangeError::BadPath);
        }
        let blob = lake.put_chunk(bytes);
        self.edit(
            path,
            Some(TreeEntry {
                path: path.to_owned(),
                blob,
                bytes: bytes.len(),
                mode,
            }),
        )
    }
}
impl Lorelake {
    /// Start only from a pinned unindexed revision. Indexed trees require
    /// explicit regeneration via commit_tree_indexed.
    pub fn begin_tree_changes(
        &self,
        name: &str,
        expected: &str,
    ) -> Result<TreeChanges, ChangeError> {
        if self.resolve_ref(name).as_deref() != Some(expected) {
            return Err(ChangeError::Stale);
        }
        let version = self
            .manifests
            .get(&expected.to_owned())
            .ok_or(ChangeError::DamagedBase)?;
        if version.content_hash() != expected || version.chunk_hashes.len() != 1 {
            return Err(ChangeError::DamagedBase);
        }
        if !version.toc.is_empty() {
            return Err(ChangeError::IndexedBase);
        }
        let base = self.tree_at(expected).ok_or(ChangeError::DamagedBase)?;
        let encoded = base.encode();
        if content_hash_hex(&encoded) != version.chunk_hashes[0]
            || encoded.len() != version.total_bytes
        {
            return Err(ChangeError::DamagedBase);
        }
        Ok(TreeChanges {
            name: name.into(),
            parent: expected.into(),
            base,
            edits: BTreeMap::new(),
        })
    }
    /// Atomic with respect to this exclusive Lorelake writer. The outer
    /// durable seal or multi-writer authority still owns cross-process CAS.
    pub fn publish_tree_changes(&mut self, changes: &TreeChanges) -> Result<String, ChangeError> {
        if self.resolve_ref(&changes.name).as_ref() != Some(&changes.parent) {
            return Err(ChangeError::Stale);
        }
        if changes.edits.is_empty() {
            return Ok(changes.parent.clone());
        }
        let mut buf = Vec::new();
        for e in changes.edits.values().flatten() {
            buf.clear();
            if !self.chunks.read_chunk_into(&e.blob, &mut buf)
                || buf.len() != e.bytes
                || content_hash_hex(&buf) != e.blob
            {
                return Err(ChangeError::MissingBlob);
            }
        }
        let keep = changes
            .base
            .entries()
            .iter()
            .filter(|e| !changes.edits.contains_key(&e.path));
        let tree = Tree::new(keep.chain(changes.edits.values().flatten()).cloned())
            .map_err(|_| ChangeError::BadPath)?;
        for entry in tree.entries() {
            if entry
                .path
                .match_indices('/')
                .any(|(i, _)| tree.get(&entry.path[..i]).is_some())
            {
                return Err(ChangeError::PathConflict);
            }
        }
        Ok(self.commit_tree(&changes.name, &tree, vec![changes.parent.clone()]))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn batch_and_fence() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let id = lake.commit_tree("main", &Tree::empty(), vec![]);
        let mut a = lake.begin_tree_changes("main", &id).unwrap();
        let b = lake.begin_tree_changes("main", &id).unwrap();
        a.put(&mut lake, "a", b"old", Mode::Blob).unwrap();
        a.remove("a").unwrap();
        assert_eq!(lake.publish_tree_changes(&a).unwrap(), id);
        a.put(&mut lake, "a", b"new", Mode::Blob).unwrap();
        a.put(&mut lake, "a/b", b"other", Mode::Blob).unwrap();
        assert_eq!(
            lake.publish_tree_changes(&a),
            Err(ChangeError::PathConflict)
        );
        a.remove("a/b").unwrap();
        assert_eq!(a.changed_paths().collect::<Vec<_>>(), ["a"]);
        let next = lake.publish_tree_changes(&a).unwrap();
        assert_eq!(lake.publish_tree_changes(&b), Err(ChangeError::Stale));
        let mut c = lake.begin_tree_changes("main", &next).unwrap();
        assert_eq!(c.get("a").unwrap().bytes, 3);
        c.remove("a").unwrap();
        let last = lake.publish_tree_changes(&c).unwrap();
        assert_eq!(lake.tree_at(&last).unwrap(), Tree::empty());
    }
}

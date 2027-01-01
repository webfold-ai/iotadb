//! Read-tracked deterministic computation on one authorized immutable tree.
//! Each scope owns one result. Never share scopes across tenants, crew
//! versions or visibility policies. Pin all non-tree inputs in the recipe.
use super::*;
use std::collections::BTreeSet;

pub struct TrackedInputs<'a> {
    lake: &'a Lorelake,
    tree: &'a Tree,
    paths: BTreeSet<String>,
}
impl TrackedInputs<'_> {
    /// Capture hits and misses so creating a formerly absent file invalidates.
    pub fn read(&mut self, path: &str) -> Result<Option<Vec<u8>>, ChangeError> {
        if !is_valid_path(path)
            || path.contains(['\r', '\n'])
            || self.paths.len() >= 4096 && !self.paths.contains(path)
        {
            return Err(ChangeError::BadPath);
        }
        self.paths.insert(path.to_owned());
        self.tree
            .get(path)
            .map(|entry| verified(self.lake, entry))
            .transpose()
    }
}
fn verified(lake: &Lorelake, e: &TreeEntry) -> Result<Vec<u8>, ChangeError> {
    let mut b = Vec::new();
    if !lake.read_chunk_into(&e.blob, &mut b)
        || b.len() != e.bytes
        || content_hash_hex(&b) != e.blob
    {
        return Err(ChangeError::MissingBlob);
    }
    Ok(b)
}
fn trace(tree: &Tree, paths: &BTreeSet<String>, recipe: &[u8; 32], scope: &str) -> Vec<u8> {
    let mut bytes = format!("tracked-v1/{scope}/{}\n", content_hash_hex(recipe)).into_bytes();
    for path in paths {
        let pin = tree.get(path).map_or("-", |entry| entry.blob.as_str());
        bytes.extend_from_slice(format!("{pin}\t{path}\n").as_bytes());
    }
    bytes
}
impl Lorelake {
    /// Return (version, produced). Reuse is valid only when every prior
    /// read has the same value and the exact authorization recipe matches.
    /// The caller must authorize the entire source and the scope on each use.
    pub fn project_tracked(
        &mut self,
        scope: &str,
        expected: &str,
        source: &str,
        recipe: [u8; 32],
        build: impl FnOnce(&mut TrackedInputs<'_>) -> Result<Vec<u8>, ChangeError>,
    ) -> Result<(String, bool), ChangeError> {
        if scope.is_empty()
            || scope.len() > 192
            || !scope
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(ChangeError::BadPath);
        }
        let mut batch = self.begin_tree_changes(&format!("tracked/{scope}"), expected)?;
        let tree = self.tree_at(source).ok_or(ChangeError::DamagedBase)?;
        let manifest = self
            .manifests
            .get(&source.to_string())
            .ok_or(ChangeError::DamagedBase)?;
        if manifest.content_hash() != source || manifest.chunk_hashes.first() != Some(&tree.hash())
        {
            return Err(ChangeError::DamagedBase);
        }
        if let (Some(reads), Some(output)) = (batch.get("reads"), batch.get("output")) {
            let old = verified(self, reads)?;
            let text = std::str::from_utf8(&old).map_err(|_| ChangeError::DamagedBase)?;
            let paths = text
                .lines()
                .skip(1)
                .map(|line| {
                    line.split_once('\t')
                        .map(|(_, p)| p.to_owned())
                        .ok_or(ChangeError::DamagedBase)
                })
                .collect::<Result<BTreeSet<_>, _>>()?;
            if trace(&tree, &paths, &recipe, scope) == old {
                verified(self, output)?;
                return Ok((expected.to_owned(), false));
            }
        }
        let mut reader = TrackedInputs {
            lake: self,
            tree: &tree,
            paths: BTreeSet::new(),
        };
        let value = build(&mut reader)?;
        let reads = trace(&tree, &reader.paths, &recipe, scope);
        batch.put(self, "reads", &reads, Mode::Blob)?;
        batch.put(self, "output", &value, Mode::Blob)?;
        Ok((self.publish_tree_changes(&batch)?, true))
    }
}

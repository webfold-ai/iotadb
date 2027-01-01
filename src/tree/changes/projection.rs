//! Incremental materialization on a host-authorized projections/<scope> ref.
//! The host pins the recipe (code, model, policy and configuration) and
//! supplies a content digest of all ordered dependencies per stable key.
//! Only explicit tombstones retire targets. Missing input means no change.
//! Producers must be deterministic and side-effect free. Seal the resulting
//! version before advancing an external source cursor.
use super::*;

#[derive(Debug, PartialEq, Eq)]
pub enum ProjectionError<E> {
    Tree(ChangeError),
    Invalid,
    Produce(E),
}
impl<E> From<ChangeError> for ProjectionError<E> {
    fn from(error: ChangeError) -> Self {
        Self::Tree(error)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProjectionReport {
    pub version: String,
    pub produced: Vec<String>,
    pub reused: usize,
    pub retired: Vec<String>,
}
fn key_ok(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 192
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}
impl Lorelake {
    /// Plan from a pinned input tree and publish one immutable revision. Use
    /// a separate ref per tenant, policy and projection. Values are Some(input
    /// digest) or None (explicit removal). Callers must resubmit all live keys
    /// when changing recipes. Old versions persist under normal retention.
    pub fn project_changes<E>(
        &mut self,
        scope: &str,
        expected: &str,
        recipe: [u8; 32],
        updates: &BTreeMap<String, Option<[u8; 32]>>,
        mut produce: impl FnMut(&str) -> Result<Vec<u8>, E>,
    ) -> Result<ProjectionReport, ProjectionError<E>> {
        if !key_ok(scope) || updates.len() > 65536 || updates.keys().any(|k| !key_ok(k)) {
            return Err(ProjectionError::Invalid);
        }
        let name = format!("projections/{scope}");
        let mut batch = self.begin_tree_changes(&name, expected)?;
        let mut report = ProjectionReport {
            version: String::new(),
            produced: vec![],
            reused: 0,
            retired: vec![],
        };
        // A recipe transition is a full migration. Refuse mixed-version results.
        let mut binding = format!("lorelake.projection.v1/{scope}/").into_bytes();
        binding.extend_from_slice(&recipe);
        let bound = content_hash_hex(&binding);
        if batch.get("recipe").map(|e| &e.blob) != Some(&bound) {
            for old in batch.base.entries() {
                if old.path == "recipe" {
                    continue;
                }
                let key = old
                    .path
                    .strip_prefix("targets/")
                    .or_else(|| old.path.strip_prefix("inputs/"))
                    .ok_or(ProjectionError::Invalid)?;
                if !updates.contains_key(key) {
                    return Err(ProjectionError::Invalid);
                }
            }
            batch.put(self, "recipe", &binding, Mode::Blob)?;
        }
        for (key, input) in updates {
            let target = format!("targets/{key}");
            let memo = format!("inputs/{key}");
            let Some(input) = input else {
                if batch.get(&target).is_some() {
                    report.retired.push(key.clone());
                }
                batch.remove(&target)?;
                batch.remove(&memo)?;
                continue;
            };
            let stamp = |entry: &TreeEntry| {
                let mut v =
                    format!("v1/{bound}/{key}/{}/{}/", entry.blob, entry.bytes).into_bytes();
                v.extend_from_slice(input);
                v
            };
            if let (Some(old), Some(tag)) = (batch.get(&target), batch.get(&memo)) {
                if tag.blob == content_hash_hex(&stamp(old)) {
                    let mut bytes = Vec::new();
                    if !self.chunks.read_chunk_into(&old.blob, &mut bytes)
                        || bytes.len() != old.bytes
                        || content_hash_hex(&bytes) != old.blob
                    {
                        return Err(ChangeError::MissingBlob.into());
                    }
                    report.reused += 1;
                    continue;
                }
            }
            let bytes = produce(key).map_err(ProjectionError::Produce)?;
            batch.put(self, &target, &bytes, Mode::Blob)?;
            let tag = stamp(batch.get(&target).ok_or(ProjectionError::Invalid)?);
            batch.put(self, &memo, &tag, Mode::Blob)?;
            report.produced.push(key.clone());
        }
        report.version = self.publish_tree_changes(&batch)?;
        Ok(report)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn crew_targets() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let mut head = lake.commit_tree("projections/crew", &Tree::empty(), vec![]);
        let mut targets: BTreeMap<String, String> = (0..100)
            .map(|i| (i.to_string(), format!("a{i}|g{}", i / 10)))
            .collect();
        let mut desired = BTreeMap::new();
        for (step, count) in [100, 0, 1, 10, 1, 0, 0].into_iter().enumerate() {
            match step {
                2 => {
                    targets.insert("7".into(), "b7|g0".into());
                }
                3 => {
                    for i in 40..50 {
                        targets.insert(i.to_string(), format!("a{i}|g4b"));
                    }
                }
                4 => {
                    targets.insert("7".into(), "retracted|g0".into());
                }
                5 => {
                    targets.remove("45");
                    desired.insert("45".into(), None);
                }
                _ => {}
            }
            for (key, value) in &targets {
                // Fixture values fit the 32-byte input slot. Hosts supply real digests.
                let mut input = [0; 32];
                input[..value.len()].copy_from_slice(value.as_bytes());
                desired.insert(key.clone(), Some(input));
            }
            let report = lake
                .project_changes("crew", &head, [1; 32], &desired, |k| {
                    Ok::<_, ()>(targets[k].as_bytes().to_vec())
                })
                .unwrap();
            assert_eq!(report.produced.len(), count);
            assert_eq!(report.reused + count, targets.len());
            assert_eq!(report.retired.len(), usize::from(step == 5));
            if count == 0 && step != 5 {
                assert_eq!(report.version, head);
            }
            head = report.version;
            let t = lake.tree_at(&head).unwrap();
            assert_eq!(t.entries().len(), 2 * targets.len() + 1);
            for (key, value) in &targets {
                assert_eq!(
                    t.get(&format!("targets/{key}")).unwrap().blob,
                    content_hash_hex(value.as_bytes())
                );
            }
        }
        assert!(lake.tree_at(&head).unwrap().get("targets/45").is_none());
        let partial = BTreeMap::from([("7".to_string(), Some([104; 32]))]);
        assert_eq!(
            lake.project_changes("crew", &head, [2; 32], &partial, |_| Ok::<_, ()>(vec![])),
            Err(ProjectionError::Invalid)
        );
        assert_eq!(
            lake.project_changes("crew", &head, [1; 32], &partial, |_| Err("failed")),
            Err(ProjectionError::Produce("failed"))
        );
        assert_eq!(lake.resolve_ref("projections/crew").unwrap(), head);
        assert_eq!(
            lake.project_changes("crew", &head, [2; 32], &desired, |k| Ok::<_, ()>(
                targets[k].as_bytes().to_vec()
            ))
            .unwrap()
            .produced
            .len(),
            99
        );
        assert!(matches!(
            lake.project_changes("crew", &head, [1; 32], &partial, |_| Ok::<_, ()>(vec![])),
            Err(ProjectionError::Tree(ChangeError::Stale))
        ));
    }
}

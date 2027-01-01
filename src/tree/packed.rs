//! Immutable packs for small projection values. Use a dedicated packs/<scope>
//! ref initialized to an empty tree. The bucket count is fixed by the first
//! publish. A change rewrites only affected buckets. An explicit None retires
//! a key. Supply authorized scope and input pins, and seal before acknowledging.
use crate::{
    chunk_hash,
    tree::{ChangeError, Mode, ProjectionError, ProjectionReport, TreeChanges},
    Lorelake,
};
use std::collections::BTreeMap;
const LIMIT: usize = 4 * 1024 * 1024;
type Rows = BTreeMap<String, ([u8; 32], Vec<u8>)>;
fn valid(k: &str) -> bool {
    (1..=192).contains(&k.len())
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
mod route;
use route::slot;
fn read(lake: &Lorelake, t: &TreeChanges, path: &str) -> Result<Option<Vec<u8>>, ChangeError> {
    let Some(e) = t.get(path) else {
        return Ok(None);
    };
    let mut b = Vec::new();
    if e.bytes > LIMIT
        || !lake.read_chunk_into(&e.blob, &mut b)
        || b.len() != e.bytes
        || chunk_hash(&b) != e.blob
    {
        return Err(ChangeError::MissingBlob);
    }
    Ok(Some(b))
}
fn header(
    lake: &Lorelake,
    t: &TreeChanges,
    scope: &str,
) -> Result<Option<(usize, [u8; 32])>, ChangeError> {
    let Some(b) = read(lake, t, "header")? else {
        return Ok(None);
    };
    if b.len() != 38 + scope.len() || &b[..4] != b"LP01" || &b[38..] != scope.as_bytes() {
        return Err(ChangeError::DamagedBase);
    }
    let n = u16::from_le_bytes([b[4], b[5]]) as usize;
    if !(1..=4096).contains(&n) {
        return Err(ChangeError::DamagedBase);
    }
    Ok(Some((
        n,
        b[6..38].try_into().map_err(|_| ChangeError::DamagedBase)?,
    )))
}
fn unpack(mut b: &[u8], i: usize, n: usize) -> Option<Rows> {
    let mut rows = Rows::new();
    while !b.is_empty() {
        let k = *b.first()? as usize;
        let len = u32::from_le_bytes(b.get(1..5)?.try_into().ok()?) as usize;
        let pin = b.get(5..37)?.try_into().ok()?;
        let key = std::str::from_utf8(b.get(37..37 + k)?).ok()?;
        let end = (37 + k).checked_add(len)?;
        if !valid(key)
            || slot(key, n) != i
            || rows
                .insert(key.to_string(), (pin, b.get(37 + k..end)?.to_vec()))
                .is_some()
        {
            return None;
        }
        b = b.get(end..)?;
    }
    Some(rows)
}
fn size(k: &str, v: &[u8]) -> usize {
    37 + k.len() + v.len()
}
/// Seed small projections from a sorted snapshot without rebuilding its input
/// map. The requested density fixes routing for this ref. Existing LP01 readers
/// only need the bucket count. As in project, a bucket may never exceed 4 MiB.
/// A failure leaves the ref unchanged.
pub fn seed<T>(
    lake: &mut Lorelake,
    scope: &str,
    expected: &str,
    recipe: [u8; 32],
    inputs: &BTreeMap<String, T>,
    rows_per_bucket: usize,
    pin: impl Fn(&T) -> [u8; 32],
    value: impl Fn(&T) -> &[u8],
) -> Result<ProjectionReport, ProjectionError<()>> {
    if !valid(scope) || inputs.len() > 1_000_000 || !(512..=8192).contains(&rows_per_bucket) {
        return Err(ProjectionError::Invalid);
    }
    let mut t = lake.begin_tree_changes(&format!("packs/{scope}"), expected)?;
    if !lake.tree_at(expected).is_some_and(|tree| tree.entries().is_empty()) {
        return Err(ProjectionError::Invalid);
    }
    let n = inputs.len().div_ceil(rows_per_bucket).max(1).next_power_of_two();
    let mut buckets = vec![Vec::new(); n];
    let mut produced = Vec::with_capacity(inputs.len());
    for (k, v) in inputs {
        let bytes = value(v);
        let out = &mut buckets[slot(k, n)];
        if !valid(k) || bytes.len() > LIMIT || size(k, bytes) > LIMIT - out.len() {
            return Err(ProjectionError::Invalid);
        }
        append_row(out, k, &pin(v), bytes);
        produced.push(k.clone());
    }
    for (i, b) in buckets.into_iter().enumerate() {
        if !b.is_empty() {
            t.put(lake, &format!("b{i}"), &b, Mode::Blob)?;
        }
    }
    t.put(lake, "header", &encode_header(n, &recipe, scope), Mode::Blob)?;
    Ok(ProjectionReport {
        version: lake.publish_tree_changes(&t)?,
        produced,
        reused: 0,
        retired: Vec::new(),
    })
}

fn encode_header(n: usize, recipe: &[u8; 32], scope: &str) -> Vec<u8> {
    let mut b = b"LP01".to_vec();
    b.extend((n as u16).to_le_bytes());
    b.extend(recipe);
    b.extend(scope.as_bytes());
    b
}

fn append_row(out: &mut Vec<u8>, k: &str, pin: &[u8; 32], v: &[u8]) {
    out.push(k.len() as u8);
    out.extend_from_slice(&(v.len() as u32).to_le_bytes());
    out.extend_from_slice(pin);
    out.extend_from_slice(k.as_bytes());
    out.extend_from_slice(v);
}

fn encode(rows: Rows) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, (pin, v)) in rows {
        append_row(&mut out, &k, &pin, &v);
    }
    out
}
fn bucket(lake: &Lorelake, t: &TreeChanges, i: usize, n: usize) -> Result<Rows, ChangeError> {
    let b = read(lake, t, &format!("b{i}"))?.unwrap_or_default();
    unpack(&b, i, n).ok_or(ChangeError::DamagedBase)
}
/// Visit current verified outputs by bucket. Copy only the values needed.
pub fn visit(
    lake: &Lorelake,
    scope: &str,
    expected: &str,
    mut f: impl FnMut(&str, &[u8]),
) -> Result<(), ChangeError> {
    if !valid(scope) {
        return Err(ChangeError::BadPath);
    }
    let t = lake.begin_tree_changes(&format!("packs/{scope}"), expected)?;
    let (n, _) = header(lake, &t, scope)?.ok_or(ChangeError::DamagedBase)?;
    for i in 0..n {
        for (k, (_, v)) in bucket(lake, &t, i, n)? {
            f(&k, &v)
        }
    }
    Ok(())
}
/// Up to 1M inputs. Choose a new scope if the fixed 4 MiB bucket budget
/// is exceeded. Changes to the recipe require resubmitting every live key.
pub fn project<E>(
    lake: &mut Lorelake,
    scope: &str,
    expected: &str,
    recipe: [u8; 32],
    updates: &BTreeMap<String, Option<[u8; 32]>>,
    mut produce: impl FnMut(&str) -> Result<Vec<u8>, E>,
) -> Result<ProjectionReport, ProjectionError<E>> {
    if !valid(scope) || updates.len() > 1_000_000 || updates.keys().any(|k| !valid(k)) {
        return Err(ProjectionError::Invalid);
    }
    let mut t = lake.begin_tree_changes(&format!("packs/{scope}"), expected)?;
    let prior = header(lake, &t, scope)?;
    if prior.is_none()
        && !lake
            .tree_at(expected)
            .is_some_and(|tree| tree.entries().is_empty())
    {
        return Err(ChangeError::DamagedBase.into());
    }
    let n = prior.map_or_else(
        || updates.len().div_ceil(512).max(1).next_power_of_two(),
        |x| x.0,
    );
    let migrate = prior.is_some_and(|(_, old)| old != recipe);
    let group = route::schedule(updates, n, migrate);
    let mut report = ProjectionReport {
        version: String::new(),
        produced: vec![],
        reused: 0,
        retired: vec![],
    };
    for (i, changes) in group {
        let mut rows = bucket(lake, &t, i, n)?;
        if migrate && rows.keys().any(|k| !updates.contains_key(k)) {
            return Err(ProjectionError::Invalid);
        }
        let mut used: usize = rows.iter().map(|(k, (_, v))| size(k, v)).sum();
        let mut dirty = false;
        for (k, pin) in changes {
            if !migrate && pin.is_some() && rows.get(k).map(|x| x.0) == *pin {
                report.reused += 1;
                continue;
            }
            if let Some((_, old)) = rows.remove(k) {
                used -= size(k, &old);
                dirty = true;
                if pin.is_none() {
                    report.retired.push(k.clone());
                }
            }
            if let Some(p) = pin {
                let v = produce(k).map_err(ProjectionError::Produce)?;
                if v.len() > LIMIT || size(k, &v) > LIMIT - used {
                    return Err(ProjectionError::Invalid);
                }
                used += size(k, &v);
                rows.insert(k.clone(), (*p, v));
                report.produced.push(k.clone());
                dirty = true;
            }
        }
        if dirty {
            let name = format!("b{i}");
            if rows.is_empty() {
                t.remove(&name)?
            } else {
                t.put(lake, &name, &encode(rows), Mode::Blob)?
            }
        }
    }
    if prior.is_none() || migrate {
        t.put(lake, "header", &encode_header(n, &recipe, scope), Mode::Blob)?;
    }
    report.version = lake.publish_tree_changes(&t)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn atomic_replay_and_rotation() {
        let mut db = Lorelake::new(64, 256, 1024);
        db.commit_tree("packs/test", &crate::tree::Tree::empty(), vec![]);
        let old = db.resolve_ref("packs/test").unwrap();
        let mut inputs = BTreeMap::from([("a".into(), Some([1; 32])), ("b".into(), Some([2; 32]))]);
        let produce = |k: &str| Ok::<_, ()>(k.as_bytes().to_vec());
        let head = project(&mut db, "test", &old, [0; 32], &inputs, produce)
            .unwrap()
            .version;
        assert!(project(&mut db, "test", &old, [0; 32], &inputs, produce).is_err());
        let r = project(&mut db, "test", &head, [0; 32], &inputs, |_| Err(())).unwrap();
        assert_eq!(r.reused, 2);
        assert_eq!(r.version, head);
        inputs.remove("a");
        assert!(project(&mut db, "test", &head, [1; 32], &inputs, produce).is_err());
        inputs.insert("a".into(), None);
        assert!(project(&mut db, "test", &head, [1; 32], &inputs, |_| Err(())).is_err());
        let r = project(&mut db, "test", &head, [1; 32], &inputs, produce).unwrap();
        assert_eq!(r.retired, ["a"]);
        let mut out = Vec::new();
        visit(&db, "test", &r.version, |_, v| out.extend_from_slice(v)).unwrap();
        assert_eq!(out, b"b");
    }
    #[test]
    fn malformed_rows() {
        let bytes = encode(BTreeMap::from([("a".into(), ([1; 32], vec![2]))]));
        for i in 1..bytes.len() {
            assert!(unpack(&bytes[..i], 0, 1).is_none());
        }
        assert!(unpack(&bytes.repeat(2), 0, 1).is_none());
        assert!(!valid("../a"));
    }
}

//! `iotadb::rel_store` — the authzed-shaped relation face, kept in the content-addressed chunk
//! store on disk instead of a RAM table.
//!
//! A RAM-only run is `DurableRel::ephemeral()`: its sets are gone when the process
//! exits. A store opened on a directory is the durable one. Each `(namespace, "object#relation")` set of subjects is one
//! row in a [`Lorelake`], and a row *is* a chunk: the set is serialised, hashed with BLAKE3 and
//! stored once under its hash, so identical sets share storage and a chunk is re-hashed when it
//! is read back from disk. Only the `(kind, id) -> hash` index is resident; the sets themselves
//! are read from disk when a check needs them.
//!
//! Guarantees:
//! - **A write is on disk before it returns.** `relate` and `unrelate` seal the store (chunks
//!   fsynced, indexes replaced atomically) and report failure as an error. If sealing fails
//!   the in-memory index is rolled back to what disk holds, so a refused write is not visible.
//! - **Reopening gives the same answers.** The set is the stored row; nothing is derived
//!   from a side file.
//! - **One relation face.** `check` is the FIFO userset walk (a member containing `#` is expanded, each node
//!   once). This store replaced the in-memory `RelGraph` (deleted); subjects are stored as a list, so a subject
//!   that contains a space is kept intact rather than split. `DurableRel::ephemeral()` is the RAM-only form.
//!
//! Not here: garbage collection of chunks that a rewritten or deleted set no longer
//! references (content-addressing keeps them until something collects),
//! and any authentication of the caller (the server decides who may write).
//!
//! Cost: a seal rewrites the small index files, so a write costs time proportional to the
//! number of sets in the store, plus one fsynced chunk. `relate_many` / `unrelate_many` take a batch
//! and seal once.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use wirefold::Table;

use crate::Lorelake;

/// Row kind that holds one relation set.
pub const KIND_REL_SET: &str = "rel:set";

/// One stored set: the subjects of `(ns, node)`, sorted so equal sets are equal chunks.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, wirefold::Term)]
pub struct RelSet {
    pub ns: String,
    /// `{object}#{relation}`.
    pub node: String,
    pub members: Vec<String>,
}

/// One tuple of a batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tuple {
    pub ns: String,
    pub object: String,
    pub relation: String,
    pub subject: String,
}

impl Tuple {
    pub fn new(ns: &str, object: &str, relation: &str, subject: &str) -> Self {
        Self {
            ns: ns.into(),
            object: object.into(),
            relation: relation.into(),
            subject: subject.into(),
        }
    }
}

fn row_id(ns: &str, node: &str) -> String {
    format!("{ns}\u{1}{node}")
}

fn check_part(what: &str, s: &str) -> io::Result<()> {
    if s.is_empty() || s.len() > 512 || s.contains('\u{1}') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{what} must be 1 to 512 bytes and contain no U+0001"),
        ));
    }
    Ok(())
}

/// The durable relation store.
pub struct DurableRel {
    lake: Lorelake,
    /// `None` keeps everything in memory (tests, and an explicit RAM-only run).
    dir: Option<PathBuf>,
}

impl DurableRel {
    /// Opens the store in `dir`, creating it if it is empty.
    ///
    /// # Errors
    ///
    /// The directory cannot be read.
    pub fn open(dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let lake = crate::open(64, 256, 4096, &dir)?;
        Ok(Self {
            lake,
            dir: Some(dir),
        })
    }

    /// A store with no disk behind it. Lost on exit; for tests and an explicit RAM-only run.
    pub fn ephemeral() -> Self {
        Self {
            lake: Lorelake::new(64, 256, 4096),
            dir: None,
        }
    }

    fn load(&self, ns: &str, node: &str) -> Option<RelSet> {
        self.lake.get_row::<RelSet>(KIND_REL_SET, &row_id(ns, node))
    }

    /// Writes the lake to disk. On failure the caller restores the snapshot it took.
    fn seal(&self) -> io::Result<()> {
        match &self.dir {
            Some(dir) => crate::seal_to_dir(&self.lake, dir).map(|_| ()),
            None => Ok(()),
        }
    }

    /// Adds a subject to `{object}#{relation}`. Idempotent. Returns whether anything changed.
    ///
    /// # Errors
    ///
    /// An invalid part, or the write could not be made durable (nothing changed).
    pub fn relate(
        &mut self,
        ns: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> io::Result<bool> {
        self.relate_many(&[Tuple::new(ns, object, relation, subject)])
            .map(|n| n > 0)
    }

    /// Removes a subject. Returns whether anything changed.
    ///
    /// # Errors
    ///
    /// As [`relate`](Self::relate).
    pub fn unrelate(
        &mut self,
        ns: &str,
        object: &str,
        relation: &str,
        subject: &str,
    ) -> io::Result<bool> {
        self.unrelate_many(&[Tuple::new(ns, object, relation, subject)])
            .map(|n| n > 0)
    }

    /// Adds a batch with one seal. All of it is durable or none of it is. Returns how many
    /// tuples were new.
    ///
    /// # Errors
    ///
    /// An invalid tuple (the whole batch is refused), or the seal failed (rolled back).
    pub fn relate_many(&mut self, tuples: &[Tuple]) -> io::Result<usize> {
        self.apply(tuples, true)
    }

    /// Removes a batch with one seal. Returns how many tuples were present.
    ///
    /// # Errors
    ///
    /// As [`relate_many`](Self::relate_many).
    pub fn unrelate_many(&mut self, tuples: &[Tuple]) -> io::Result<usize> {
        self.apply(tuples, false)
    }

    fn apply(&mut self, tuples: &[Tuple], add: bool) -> io::Result<usize> {
        for t in tuples {
            check_part("namespace", &t.ns)?;
            check_part("object", &t.object)?;
            check_part("relation", &t.relation)?;
            check_part("subject", &t.subject)?;
        }
        let snapshot = self.lake.clone();
        let mut changed = 0;
        for t in tuples {
            let node = format!("{}#{}", t.object, t.relation);
            let mut members: BTreeSet<String> = self
                .load(&t.ns, &node)
                .map(|s| s.members.into_iter().collect())
                .unwrap_or_default();
            let did = if add {
                members.insert(t.subject.clone())
            } else {
                members.remove(&t.subject)
            };
            if !did {
                continue;
            }
            changed += 1;
            let id = row_id(&t.ns, &node);
            if members.is_empty() {
                self.lake.rows.remove(&(KIND_REL_SET.to_string(), id));
            } else {
                let set = RelSet {
                    ns: t.ns.clone(),
                    node,
                    members: members.into_iter().collect(),
                };
                self.lake.put_row(KIND_REL_SET, &id, &set);
            }
        }
        if changed == 0 {
            return Ok(0);
        }
        if let Err(e) = self.seal() {
            self.lake = snapshot;
            return Err(e);
        }
        Ok(changed)
    }

    /// The subjects directly in `{object}#{relation}`, sorted.
    pub fn members(&self, ns: &str, object: &str, relation: &str) -> Vec<String> {
        self.load(ns, &format!("{object}#{relation}"))
            .map(|s| s.members)
            .unwrap_or_default()
    }

    /// Whether `subject` is in `{object}#{relation}`, directly or through userset references:
    /// the FIFO userset walk, reading each set from
    /// the chunk store as it is reached.
    pub fn check(&self, ns: &str, object: &str, relation: &str, subject: &str) -> bool {
        let mut worklist = VecDeque::from([format!("{object}#{relation}")]);
        // The set merge face: a node is expanded once.
        let mut seen: Table<String, ()> = Table::new();
        while let Some(node) = worklist.pop_front() {
            if seen.get(&node).is_some() {
                continue;
            }
            seen.put(node.clone(), ());
            let members = self.load(ns, &node).map(|s| s.members).unwrap_or_default();
            if members.iter().any(|m| m == subject) {
                return true;
            }
            for m in members {
                if m.contains('#') {
                    worklist.push_back(m);
                }
            }
        }
        false
    }

    /// Nodes reachable from `start` in EXACTLY `depth` hops under `relation`: a level frontier, not cumulative,
    /// never including `start` (depth 0 is the empty set). It walks literal same-relation edges only (a plain
    /// directed edge `u -> v` is `relate(ns, u, relation, v)`; it does not follow `#` userset references), which is
    /// what an exact-depth BFS query needs and the existential `check` cannot answer. A reverse relation
    /// (`relate(ns, v, "{relation}_rev", u)`) plus depth 1 gives parent lookup. Ported from the deleted `RelGraph`.
    pub fn reachable_at_depth(
        &self,
        ns: &str,
        start: &str,
        relation: &str,
        depth: usize,
    ) -> Vec<String> {
        if depth == 0 {
            return Vec::new();
        }
        let mut frontier: BTreeSet<String> = BTreeSet::from([start.to_string()]);
        let mut visited = frontier.clone();
        for _ in 0..depth {
            let mut next = BTreeSet::new();
            for node in &frontier {
                for m in self.members(ns, node, relation) {
                    if !visited.contains(&m) {
                        next.insert(m);
                    }
                }
            }
            visited.extend(next.iter().cloned());
            frontier = next;
        }
        frontier.into_iter().collect()
    }

    /// How many sets are stored.
    pub fn len(&self) -> usize {
        self.lake
            .rows
            .iter()
            .filter(|((kind, _), _)| kind == KIND_REL_SET)
            .count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "iotadb-rel-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_relation_survives_a_reopen_and_a_removal_does_too() {
        let dir = scratch("reopen");
        {
            let mut r = DurableRel::open(&dir).unwrap();
            assert!(r.relate("acme", "doc:1", "viewer", "user:ann").unwrap());
            assert!(
                !r.relate("acme", "doc:1", "viewer", "user:ann").unwrap(),
                "idempotent"
            );
            r.relate("acme", "doc:1", "viewer", "user:bob").unwrap();
            r.relate("acme", "doc:2", "viewer", "user:ann").unwrap();
        }
        {
            let mut r = DurableRel::open(&dir).unwrap();
            assert!(r.check("acme", "doc:1", "viewer", "user:ann"));
            assert!(r.check("acme", "doc:1", "viewer", "user:bob"));
            assert_eq!(r.len(), 2);
            assert!(r.unrelate("acme", "doc:1", "viewer", "user:bob").unwrap());
            assert!(r.unrelate("acme", "doc:2", "viewer", "user:ann").unwrap());
        }
        let r = DurableRel::open(&dir).unwrap();
        assert!(r.check("acme", "doc:1", "viewer", "user:ann"));
        assert!(
            !r.check("acme", "doc:1", "viewer", "user:bob"),
            "the removal is durable"
        );
        assert_eq!(r.len(), 1, "an emptied set is gone, not just empty");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_sets_are_chunks_on_disk_not_just_an_index() {
        let dir = scratch("chunks");
        let mut r = DurableRel::open(&dir).unwrap();
        r.relate("acme", "doc:1", "viewer", "user:ann").unwrap();
        // Content addressing: a chunk file exists under chunks/, named by hash, and the
        // identical set under another key is the same chunk.
        let count = |d: &Path| -> usize {
            std::fs::read_dir(d.join("chunks"))
                .unwrap()
                .flatten()
                .filter(|b| b.path().is_dir())
                .map(|b| std::fs::read_dir(b.path()).unwrap().flatten().count())
                .sum()
        };
        let one = count(&dir);
        assert!(one >= 1);
        r.relate("acme", "doc:1", "viewer", "user:ann").unwrap();
        assert_eq!(count(&dir), one, "no new chunk for a no-op");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_chunk_corrupted_on_disk_is_not_served_as_an_answer() {
        let dir = scratch("corrupt");
        {
            let mut r = DurableRel::open(&dir).unwrap();
            r.relate("acme", "doc:1", "viewer", "user:ann").unwrap();
        }
        // Flip every chunk file's bytes; the reopened store must not claim the relation.
        for bucket in std::fs::read_dir(dir.join("chunks")).unwrap().flatten() {
            if bucket.path().is_dir() {
                for f in std::fs::read_dir(bucket.path()).unwrap().flatten() {
                    std::fs::write(f.path(), b"{\"tampered\":true}").unwrap();
                }
            }
        }
        let r = DurableRel::open(&dir).unwrap();
        assert!(
            !r.check("acme", "doc:1", "viewer", "user:ann"),
            "a chunk whose bytes no longer hash to its name is not trusted"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn userset_references_are_followed_and_cycles_terminate() {
        let mut r = DurableRel::ephemeral();
        r.relate("n", "doc:1", "viewer", "group:eng#member")
            .unwrap();
        r.relate("n", "group:eng", "member", "group:core#member")
            .unwrap();
        r.relate("n", "group:core", "member", "user:ann").unwrap();
        r.relate("n", "group:core", "member", "group:eng#member")
            .unwrap(); // cycle
        assert!(r.check("n", "doc:1", "viewer", "user:ann"));
        assert!(!r.check("n", "doc:1", "viewer", "user:zed"));
        assert!(
            !r.check("other", "doc:1", "viewer", "user:ann"),
            "namespaces are separate"
        );
    }

    #[test]
    fn a_subject_with_a_space_is_kept_intact() {
        let mut r = DurableRel::ephemeral();
        r.relate("n", "doc:1", "viewer", "user:ann lee").unwrap();
        assert!(r.check("n", "doc:1", "viewer", "user:ann lee"));
        assert!(
            !r.check("n", "doc:1", "viewer", "user:ann"),
            "a space-splitting store would have split this"
        );
        assert_eq!(
            r.members("n", "doc:1", "viewer"),
            vec!["user:ann lee".to_string()]
        );
    }

    #[test]
    fn invalid_parts_refuse_the_whole_batch() {
        let mut r = DurableRel::ephemeral();
        let err = r
            .relate_many(&[
                Tuple::new("n", "doc:1", "viewer", "user:ann"),
                Tuple::new("n", "doc:1", "viewer", ""),
            ])
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            r.is_empty(),
            "the valid tuple of a refused batch was not applied"
        );
    }

    #[test]
    fn a_failed_seal_rolls_the_write_back() {
        let dir = scratch("failseal");
        let mut r = DurableRel::open(&dir).unwrap();
        r.relate("n", "doc:1", "viewer", "user:ann").unwrap();
        // Make the directory unwritable by replacing it with a file, so the next seal fails.
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::write(&dir, b"not a directory").unwrap();
        let err = r.relate("n", "doc:1", "viewer", "user:bob");
        assert!(err.is_err(), "the write must not claim success");
        assert!(
            !r.check("n", "doc:1", "viewer", "user:bob"),
            "and must not be visible"
        );
        assert!(
            r.check("n", "doc:1", "viewer", "user:ann"),
            "earlier state intact"
        );
        let _ = std::fs::remove_file(&dir);
    }

    /// Measures single-write latency against store size. `cargo test --release -- --ignored --nocapture write_cost`.
    #[test]
    #[ignore = "measurement, prints numbers"]
    fn write_cost_by_store_size() {
        use std::time::Instant;
        let dir = scratch("cost");
        let mut r = DurableRel::open(&dir).unwrap();
        let mut have = 0usize;
        for target in [100usize, 1_000, 5_000, 20_000] {
            let batch: Vec<Tuple> = (have..target)
                .map(|i| {
                    Tuple::new(
                        "n",
                        &format!("doc:{i}"),
                        "viewer",
                        &format!("user:{}", i % 97),
                    )
                })
                .collect();
            let t = Instant::now();
            r.relate_many(&batch).unwrap();
            let bulk = t.elapsed();
            have = target;
            let t = Instant::now();
            for i in 0..20 {
                r.relate(
                    "n",
                    &format!("doc:{}", i % target),
                    "editor",
                    &format!("w{target}-{i}"),
                )
                .unwrap();
            }
            let each = t.elapsed() / 20;
            println!("COST sets={target} bulk_batch={bulk:?} single_write={each:?}");
        }
        let t = Instant::now();
        let r2 = DurableRel::open(&dir).unwrap();
        println!("COST reopen {} sets in {:?}", r2.len(), t.elapsed());
        let t = Instant::now();
        for i in 0..1000 {
            let _ = r2.check("n", &format!("doc:{i}"), "viewer", "user:1");
        }
        println!("COST 1000 checks (cold chunk reads) {:?}", t.elapsed());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Over a generated graph with removals, the answers keep the properties the walk is defined by:
    /// a direct member is always found, and a userset reference passes on every user its target set reaches.
    #[test]
    fn answers_keep_the_userset_laws_on_generated_graphs() {
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % m
        };
        let objs = ["doc:a", "doc:b", "group:x", "group:y", "group:z"];
        let rels = ["viewer", "member"];
        let subs = [
            "user:1",
            "user:2",
            "user:3",
            "group:x#member",
            "group:y#member",
            "group:z#viewer",
        ];
        let mut d = DurableRel::ephemeral();
        let mut checks = 0;
        for step in 0..600 {
            let (o, rl, s) = (
                objs[next(objs.len() as u64) as usize],
                rels[next(rels.len() as u64) as usize],
                subs[next(subs.len() as u64) as usize],
            );
            if next(4) == 0 {
                d.unrelate("n", o, rl, s).unwrap();
            } else {
                d.relate("n", o, rl, s).unwrap();
            }
            if step % 5 == 0 {
                for o in objs {
                    for rl in rels {
                        let direct = d.members("n", o, rl);
                        for s in subs {
                            if direct.iter().any(|m| m == s) {
                                assert!(
                                    d.check("n", o, rl, s),
                                    "step {step}: direct member {s} of {o}#{rl}"
                                );
                            }
                            checks += 1;
                        }
                        for m in direct.iter().filter(|m| m.contains('#')) {
                            let (obj, rel) = m.split_once('#').unwrap();
                            for u in ["user:1", "user:2", "user:3"] {
                                if d.check("n", obj, rel, u) {
                                    assert!(
                                        d.check("n", o, rl, u),
                                        "step {step}: {u} reaches {o}#{rl} through {m}"
                                    );
                                }
                                checks += 1;
                            }
                        }
                    }
                }
            }
        }
        assert!(checks > 5000);
    }

    #[test]
    fn reachable_at_depth_returns_the_exact_level_frontier() {
        let mut g = DurableRel::ephemeral();
        for (a, b) in [("a", "b"), ("b", "c"), ("c", "d")] {
            g.relate("graph", a, "edge", b).unwrap();
        }
        assert!(g.reachable_at_depth("graph", "a", "edge", 0).is_empty());
        assert_eq!(
            g.reachable_at_depth("graph", "a", "edge", 1),
            vec!["b".to_string()]
        );
        assert_eq!(
            g.reachable_at_depth("graph", "a", "edge", 3),
            vec!["d".to_string()]
        );
        assert!(g.reachable_at_depth("graph", "a", "edge", 4).is_empty());
        // a self-loop must not make a node its own parent
        g.relate("graph", "y", "edge_rev", "x").unwrap();
        g.relate("graph", "y", "edge_rev", "y").unwrap();
        assert_eq!(
            g.reachable_at_depth("graph", "y", "edge_rev", 1),
            vec!["x".to_string()]
        );
    }
}

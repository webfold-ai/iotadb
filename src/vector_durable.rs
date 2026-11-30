//! The vector face's store: vectors that survive a restart, kept as chunks in a [`Lorelake`].
//!
//! The vector face (`http.rs` `/:table/vector/ingest`, `/:table/nearest`, `/:table/k_nearest`) used to keep each table's
//! corpus in a `Vec` in process memory. This is the same fix `DurableRel` made for the relation face, on the same
//! substrate: a table is a ref `vec/<table>` in a lake; every ingest request appends ONE payload (the delta's vectors) to
//! that ref's version, and the payload's chunks are content-addressed (BLAKE3) and re-hashed when they are read back.
//!
//! ## What is stored, and what is not decided here
//!
//! The payload is a sequence of records `[id u64 LE][dims u32 LE][dims x f32 bits LE]`. The **exact `f32` bit patterns** are
//! stored, so storage is lossless. **Ranking is unchanged**: the in-memory table is the same `Vec<(u64, Vec<f32>)>` in ingest
//! order and the query is the same `KdTree` as before, so a reopened store answers exactly as the in-memory one did. Integer-only
//! ranking is a separate, later slice (`docs/design/faces-on-chunks.md`, sections 9 and 11). No TOC `Vec` segment is filed in this
//! slice: nothing would read it (the ranking does not), and `QuantIndex`'s build path was not verified float-free.
//!
//! ## Guarantees
//!
//! * **fsync before the ACK.** [`VectorStore::ingest`] appends to a private clone of the lake, seals it (chunks and directories
//!   fsynced, then the index files) and only then publishes it and updates the in-memory table. A refused seal is an error, the
//!   in-memory table and the lake are unchanged, and nothing was acknowledged.
//! * **Reopen gives the same answers.** [`VectorStore::open`] reads each `vec/<table>` ref's whole payload (every chunk re-hashed
//!   on the disk read path) and rebuilds the in-memory tables in ingest order. A missing or corrupt chunk, or a payload that does
//!   not parse, refuses to open: a store that quietly starts without a table is the failure this guards against.
//! * RAM-only is named: [`VectorStore::ephemeral`].
//!
//! Cost, stated: a seal rewrites the small index files and walks the resident chunks, and the lake is cloned per ingest (as in
//! `rel_store`), so an ingest costs time proportional to the lake, plus one fsynced delta. Vectors also stay resident in RAM
//! (the in-memory table is the ranking input). Neither is changed by this slice.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::durable_fs::{Defect, FsOps, RealFs};
use crate::{Lorelake, Versioned};

/// One table's vectors in ingest order: `(id, embedding)`.
pub type Points = Vec<(u64, Vec<f32>)>;
/// Every table's vectors, by table name.
pub type Tables = HashMap<String, Points>;

/// The ref prefix under which a table's version chain lives.
const REF_PREFIX: &str = "vec/";
/// Lake chunking: content-defined, so an appended delta shares every earlier chunk.
const CHUNK: (usize, usize, usize) = (1024, 4096, 16384);

struct Durable {
    dir: PathBuf,
    /// The sealed state. Held across an ingest so writers are ordered; the in-memory `mem` is derived from it.
    lake: tokio::sync::Mutex<Lorelake>,
}

/// The vector face's state: the in-memory tables the queries rank over, and (when there is a directory) the lake they are
/// made durable in.
#[derive(Clone)]
pub struct VectorStore {
    mem: Versioned<Tables>,
    durable: Option<Arc<Durable>>,
}

fn encode(rows: &[(u64, Vec<f32>)]) -> Vec<u8> {
    let lossy = crate::mutant::active("vec-lossy-bits");
    let mut out = Vec::new();
    for (id, v) in rows {
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(&(v.len() as u32).to_le_bytes());
        for x in v {
            let bits = if lossy { x.to_bits() & 0xFFFF_0000 } else { x.to_bits() };
            out.extend_from_slice(&bits.to_le_bytes());
        }
    }
    out
}

fn decode(mut bytes: &[u8]) -> Option<Points> {
    let mut out = Vec::new();
    while !bytes.is_empty() {
        if bytes.len() < 12 {
            return None;
        }
        let id = u64::from_le_bytes(bytes[..8].try_into().ok()?);
        let dims = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
        bytes = &bytes[12..];
        let need = dims.checked_mul(4)?;
        if bytes.len() < need {
            return None;
        }
        let v = bytes[..need].chunks_exact(4).map(|c| f32::from_bits(u32::from_le_bytes([c[0], c[1], c[2], c[3]]))).collect();
        bytes = &bytes[need..];
        out.push((id, v));
    }
    Some(out)
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

impl VectorStore {
    /// A store with no disk behind it: lost on exit. `initial` seeds the tables (the demo corpus). For tests and an explicit
    /// RAM-only run.
    #[must_use]
    pub fn ephemeral(initial: Tables) -> Self {
        Self { mem: Versioned::new(initial), durable: None }
    }

    /// Opens the store in `dir` (created if empty) and rebuilds every table from its chunks.
    ///
    /// # Errors
    ///
    /// The directory cannot be read, a chunk a version names is missing or fails its re-hash, or a payload does not parse. The
    /// server must not start in any of these cases.
    pub fn open(dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let lake = crate::open(CHUNK.0, CHUNK.1, CHUNK.2, &dir)?;
        // `load_from_dir` DROPS a version whose chunk is missing, and the ref with it, so the table would silently not be there.
        // Compare against the refs file as written: a `vec/` ref on disk that the loaded lake no longer has is a refusal.
        let on_disk = std::fs::read_to_string(dir.join("refs")).unwrap_or_default();
        for line in on_disk.lines() {
            let name = crate::unesc(line.split_once('\t').map_or(line, |(n, _)| n));
            if name.starts_with(REF_PREFIX) && lake.resolve_ref(&name).is_none() {
                return Err(invalid(format!("vector table {name}: a chunk of its version is missing (refusing to start)")));
            }
        }
        let mut tables = Tables::new();
        for name in lake.list_refs() {
            let Some(table) = name.strip_prefix(REF_PREFIX) else { continue };
            let head = lake.resolve_ref(&name).ok_or_else(|| invalid(format!("ref {name} has no version")))?;
            // `checkout` is all-or-nothing and re-hashes every chunk it reads from disk.
            let bytes = lake
                .checkout(&head)
                .ok_or_else(|| invalid(format!("vector table {table}: a chunk is missing or does not match its hash (refusing to start)")))?;
            let points = decode(&bytes).ok_or_else(|| invalid(format!("vector table {table}: the stored payload does not parse (refusing to start)")))?;
            tables.insert(table.to_string(), points);
        }
        Ok(Self { mem: Versioned::new(tables), durable: Some(Arc::new(Durable { dir, lake: tokio::sync::Mutex::new(lake) })) })
    }

    /// A pinned, immutable view of every table, for ranking. No lock is held.
    pub async fn pin(&self) -> Arc<Tables> {
        self.mem.pin().await
    }

    /// Appends `rows` to `table` and returns the table's new length. With a directory the append is sealed (fsynced) before it
    /// is visible; see the module doc.
    ///
    /// # Errors
    ///
    /// The append could not be made durable. Nothing changed.
    pub async fn ingest(&self, table: &str, rows: Points) -> io::Result<usize> {
        self.ingest_with(&mut RealFs, table, rows).await
    }

    /// [`ingest`](Self::ingest) over an injectable filesystem (the crash tests' seam).
    ///
    /// # Errors
    ///
    /// As [`ingest`](Self::ingest).
    pub async fn ingest_with<F: FsOps>(&self, fs: &mut F, table: &str, rows: Points) -> io::Result<usize> {
        let Some(d) = &self.durable else {
            return Ok(self
                .mem
                .write(|t| {
                    let points = t.entry(table.to_string()).or_default();
                    points.extend(rows);
                    points.len()
                })
                .await);
        };
        if rows.is_empty() {
            // Nothing to store, so no table is created: an empty table would not survive a restart.
            return Ok(self.mem.pin().await.get(table).map_or(0, Vec::len));
        }
        let mut lake = d.lake.lock().await;
        let payload = encode(&rows);
        let ref_name = format!("{REF_PREFIX}{table}");
        let mut next = lake.clone();
        if next.resolve_ref(&ref_name).is_some() {
            next.append_indexed(&ref_name, &payload, &[]).ok_or_else(|| invalid(format!("vector table {table}: the head version is unknown")))?;
        } else {
            next.commit_indexed(&ref_name, &payload, &[]);
        }
        // The ACK point: the delta's chunks, then the index naming them, are on disk before this returns. A mutant skips it.
        if !crate::mutant::active("vec-skip-seal") {
            crate::seal_to_dir_with(fs, &next, &d.dir, Defect::None)?;
        }
        *lake = next;
        Ok(self
            .mem
            .write(|t| {
                let points = t.entry(table.to_string()).or_default();
                points.extend(rows);
                points.len()
            })
            .await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::KdTree;

    fn scratch(tag: &str) -> PathBuf {
        let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(".test-data").join(format!("vec-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// A deterministic corpus in `[-1, 1)`, including values that differ only in their low mantissa bits (so a lossy store
    /// would show), generated with integer arithmetic only.
    fn corpus(n: u64, dims: usize) -> Points {
        (0..n)
            .map(|i| {
                let v = (0..dims)
                    .map(|d| {
                        let mut z = (i * 1_000_003 + d as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                        z ^= z >> 29;
                        z = z.wrapping_mul(0xBF58_476D_1CE4_E5B9);
                        // 24 random bits to a float in [-1, 1): exact in f32, with live low mantissa bits.
                        ((z >> 40) as f32 / 8_388_608.0) - 1.0
                    })
                    .collect();
                (i, v)
            })
            .collect()
    }

    /// What `http.rs` answers for `k_nearest`: the same `KdTree` over the table in ingest order.
    fn ranked(points: &Points, query: &[f32], k: usize) -> Vec<u64> {
        KdTree::build(points.iter().map(|(id, v)| (v.clone(), *id)).collect()).k_nearest(query, k)
    }

    fn bits(points: &Points) -> Vec<(u64, Vec<u32>)> {
        points.iter().map(|(id, v)| (*id, v.iter().map(|x| x.to_bits()).collect())).collect()
    }

    struct SyncFails(RealFs);
    impl FsOps for SyncFails {
        fn create_dir_all(&mut self, d: &Path) -> io::Result<()> { self.0.create_dir_all(d) }
        fn write_file(&mut self, p: &Path, b: &[u8]) -> io::Result<()> { self.0.write_file(p, b) }
        fn sync_file(&mut self, _p: &Path) -> io::Result<()> { Err(io::Error::other("injected: fsync failed")) }
        fn rename(&mut self, a: &Path, b: &Path) -> io::Result<()> { self.0.rename(a, b) }
        fn sync_dir(&mut self, d: &Path) -> io::Result<()> { self.0.sync_dir(d) }
        fn file_len(&self, p: &Path) -> Option<u64> { self.0.file_len(p) }
    }

    #[test]
    fn the_payload_round_trips_every_f32_bit_pattern() {
        let rows: Points = vec![(7, vec![f32::from_bits(0x0000_0001), -0.0, f32::INFINITY, f32::from_bits(0x7FC0_0001), 1.000_000_2])];
        assert_eq!(bits(&decode(&encode(&rows)).unwrap()), bits(&rows), "lossless, including subnormals, -0.0 and a NaN payload");
        assert!(decode(&[1, 2, 3]).is_none(), "a short payload does not parse");
    }

    /// The differential test: after a reopen the store holds the same bits in the same order, and ranks exactly as (a) the
    /// store did before the reopen and (b) a fresh in-memory table fed the same rows, for several queries and k.
    #[tokio::test]
    async fn reopen_gives_the_same_bits_and_the_same_nearest_neighbours_as_the_in_memory_face() {
        let dir = scratch("differential");
        let all = corpus(200, 8);
        let store = VectorStore::open(&dir).unwrap();
        for batch in all.chunks(50) {
            store.ingest("t", batch.to_vec()).await.unwrap();
        }
        let before = store.pin().await.get("t").unwrap().clone();
        let oracle = VectorStore::ephemeral(Tables::new());
        oracle.ingest("t", all.clone()).await.unwrap();
        let oracle = oracle.pin().await.get("t").unwrap().clone();
        drop(store);

        let reopened = VectorStore::open(&dir).unwrap();
        let after = reopened.pin().await.get("t").unwrap().clone();
        assert_eq!(bits(&after), bits(&all), "reopen must give back the exact bits in ingest order");
        for q in corpus(12, 8).into_iter().map(|(_, v)| v) {
            for k in [1usize, 5, 10] {
                let want = ranked(&oracle, &q, k);
                assert_eq!(ranked(&before, &q, k), want, "before the reopen");
                assert_eq!(ranked(&after, &q, k), want, "after the reopen, k={k}");
            }
        }
    }

    /// The control: a RAM-only store given the same writes holds nothing after a "restart" (a new store on the same directory
    /// path that it never wrote to). If this passed, the differential test above could not fail.
    #[tokio::test]
    async fn control_a_ram_only_store_loses_the_vectors() {
        let dir = scratch("ram-control");
        let ram = VectorStore::ephemeral(Tables::new());
        ram.ingest("t", corpus(20, 4)).await.unwrap();
        drop(ram);
        let reopened = VectorStore::open(&dir).unwrap();
        assert!(reopened.pin().await.get("t").is_none(), "nothing was written to the directory, so nothing can come back");
    }

    #[tokio::test]
    async fn an_ingest_that_cannot_fsync_is_refused_and_leaves_no_trace() {
        let dir = scratch("fsync-fails");
        let store = VectorStore::open(&dir).unwrap();
        let refused = store.ingest_with(&mut SyncFails(RealFs), "t", corpus(5, 4)).await;
        assert!(refused.is_err(), "a seal that cannot fsync must not be acknowledged");
        assert!(store.pin().await.get("t").is_none(), "an unacknowledged ingest must not be visible");
        drop(store);
        assert!(VectorStore::open(&dir).unwrap().pin().await.get("t").is_none(), "nor after a reopen");
        // The control: the same ingest over a healthy filesystem is acknowledged and survives.
        let store = VectorStore::open(&dir).unwrap();
        store.ingest("t", corpus(5, 4)).await.unwrap();
        drop(store);
        assert_eq!(VectorStore::open(&dir).unwrap().pin().await.get("t").map(Vec::len), Some(5));
    }

    #[tokio::test]
    async fn a_missing_chunk_refuses_to_open_instead_of_dropping_the_table() {
        let dir = scratch("missing");
        let store = VectorStore::open(&dir).unwrap();
        store.ingest("t", corpus(100, 8)).await.unwrap();
        drop(store);
        let mut removed = false;
        for bucket in std::fs::read_dir(dir.join("chunks")).unwrap() {
            for chunk in std::fs::read_dir(bucket.unwrap().path()).unwrap() {
                let path = chunk.unwrap().path();
                if std::fs::metadata(&path).unwrap().len() > 64 {
                    std::fs::remove_file(&path).unwrap();
                    removed = true;
                }
            }
        }
        assert!(removed);
        assert!(VectorStore::open(&dir).is_err(), "a table whose chunk is gone must stop the server, not vanish");
    }

    #[tokio::test]
    async fn a_corrupt_chunk_refuses_to_open() {
        let dir = scratch("corrupt");
        let store = VectorStore::open(&dir).unwrap();
        store.ingest("t", corpus(100, 8)).await.unwrap();
        drop(store);
        let mut flipped = false;
        for bucket in std::fs::read_dir(dir.join("chunks")).unwrap() {
            for chunk in std::fs::read_dir(bucket.unwrap().path()).unwrap() {
                let path = chunk.unwrap().path();
                let mut bytes = std::fs::read(&path).unwrap();
                if bytes.len() > 64 {
                    bytes[40] ^= 0x01;
                    std::fs::write(&path, &bytes).unwrap();
                    flipped = true;
                }
            }
        }
        assert!(flipped, "the test must corrupt at least one data chunk");
        assert!(VectorStore::open(&dir).is_err(), "a chunk that does not match its hash must refuse to open, not serve wrong vectors");
    }
}

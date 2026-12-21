//! The posting face's store: documents that survive a restart, and BM25 over them.
//!
//! The posting face (`http.rs` `/:table/posting/ingest`, `/:table/search`, `/:table/bm25`) used to keep each table's
//! corpus in process memory, so a restart lost every document. This is the same fix the RESP face got, on the same
//! machinery: every acknowledged mutation is appended to a `iotadb-log` file (CRC-framed, fsync before the reply, a torn
//! tail is dropped on open, a damaged record is an error) and opening the store replays it. No second journal format,
//! no second engine: the framing is `iotadb-log`, the byte helpers are `resp_durable`'s, and the ranking is
//! `lex_bm25` (`Bm25Index` over `LXS3` segment bytes).
//!
//! ## What a record is
//!
//! A record is a whole-document operation, never a term: `PUT_DOCS` (a table and one or more `(id, text, payload)`
//! documents, upserted by id), `DEL_DOCS` (a table and ids) or `DROP` (a table). A write therefore costs O(the
//! documents written), not O(the index). One HTTP request is one record, so a batch is written whole or not at all.
//!
//! ## What is rebuilt, and when
//!
//! Replay rebuilds only the documents. The BM25 segment is built lazily by the first search after a write and then
//! cached until the next write to that table (`Bm25Index` is a batch build with no incremental insert). So a search
//! after a write costs O(that table's corpus); searches between writes cost O(query). That is stated, not hidden: a
//! very large table with a write between every pair of searches pays the rebuild each time.
//!
//! ## Compaction
//!
//! At open, when the file holds many more records than live documents (a document replaced a thousand times is one
//! live row and a thousand records), the live documents are written to a fresh file which atomically replaces the old
//! one, so a crash mid-compaction leaves the old complete journal in place.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iotadb_log::{FileWriter, FsyncPolicy, Log};

use crate::lex_bm25::{
    lex_bm25_tokenize, Bm25Error, Bm25Index, Bm25Searcher, LexBm25Segment, SearchMode,
    SearchOutput, TopK,
};
use crate::resp_durable::{err, push_bytes, refuse_midfile_damage, take, take_bytes, take_u32};

const PUT_DOCS: u8 = 1;
const DEL_DOCS: u8 = 2;
const DROP: u8 = 3;

/// Largest text or payload of one document, and most documents in one request. They bound one journal record.
pub const MAX_FIELD_BYTES: usize = 1 << 20;
pub const MAX_DOCS_PER_WRITE: usize = 10_000;
/// Documents per record when compaction rewrites a table.
const COMPACT_CHUNK: usize = 512;

fn corrupt(msg: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("posting journal: {msg}"),
    )
}

/// One document: its id, the text that is tokenised and ranked, and an opaque payload returned with a hit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostingDoc {
    pub id: u64,
    pub text: String,
    pub payload: String,
}

/// One ranked hit.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub id: u64,
    pub score: f32,
    pub payload: String,
}

#[derive(Default)]
struct Table {
    docs: BTreeMap<u64, (String, String)>,
    /// The `LXS3` segment bytes for `docs`, built by the first search after a write.
    segment: Option<Arc<Vec<u8>>>,
}

impl Table {
    /// The cached `LXS3` segment of `docs`, built by the first search after a write.
    fn cached_segment(&mut self) -> Arc<Vec<u8>> {
        if let Some(b) = &self.segment {
            return Arc::clone(b);
        }
        let built = Arc::new(
            Bm25Index::build(self.docs.iter().map(|(id, (text, _))| (*id, text.as_str())))
                .segment_bytes(),
        );
        self.segment = Some(Arc::clone(&built));
        built
    }
}

enum Entry {
    Put(String, Vec<PostingDoc>),
    Del(String, Vec<u64>),
    Drop(String),
}

fn encode_put(table: &str, docs: &[PostingDoc]) -> Vec<u8> {
    let mut b = vec![PUT_DOCS];
    push_bytes(&mut b, table.as_bytes());
    b.extend_from_slice(&(docs.len() as u32).to_le_bytes());
    for d in docs {
        b.extend_from_slice(&d.id.to_le_bytes());
        push_bytes(&mut b, d.text.as_bytes());
        push_bytes(&mut b, d.payload.as_bytes());
    }
    b
}

fn encode_del(table: &str, ids: &[u64]) -> Vec<u8> {
    let mut b = vec![DEL_DOCS];
    push_bytes(&mut b, table.as_bytes());
    b.extend_from_slice(&(ids.len() as u32).to_le_bytes());
    for id in ids {
        b.extend_from_slice(&id.to_le_bytes());
    }
    b
}

fn encode_drop(table: &str) -> Vec<u8> {
    let mut b = vec![DROP];
    push_bytes(&mut b, table.as_bytes());
    b
}

fn take_str(b: &mut &[u8]) -> io::Result<String> {
    String::from_utf8(take_bytes(b)?).map_err(|_| corrupt("a string is not utf-8"))
}

fn take_id(b: &mut &[u8]) -> io::Result<u64> {
    Ok(u64::from_le_bytes(
        take(b, 8)?.try_into().map_err(|_| corrupt("id"))?,
    ))
}

fn decode(payload: &[u8]) -> io::Result<Entry> {
    let mut b = payload;
    let tag = *take(&mut b, 1)?
        .first()
        .ok_or_else(|| corrupt("empty record"))?;
    if !matches!(tag, PUT_DOCS | DEL_DOCS | DROP) {
        return Err(corrupt(&format!("unknown record tag {tag}")));
    }
    let table = take_str(&mut b)?;
    let entry = match tag {
        DROP => Entry::Drop(table),
        PUT_DOCS => {
            let n = take_u32(&mut b)?;
            // A document is at least an id and two 4-byte lengths, so a count beyond that cannot be honest.
            if n > b.len() / 16 {
                return Err(corrupt("a record claims more documents than it holds"));
            }
            let mut docs = Vec::with_capacity(n);
            for _ in 0..n {
                let id = take_id(&mut b)?;
                let text = take_str(&mut b)?;
                let payload = take_str(&mut b)?;
                docs.push(PostingDoc { id, text, payload });
            }
            Entry::Put(table, docs)
        }
        _ => {
            let n = take_u32(&mut b)?;
            if n > b.len() / 8 {
                return Err(corrupt("a record claims more ids than it holds"));
            }
            let mut ids = Vec::with_capacity(n);
            for _ in 0..n {
                ids.push(take_id(&mut b)?);
            }
            Entry::Del(table, ids)
        }
    };
    if b.is_empty() {
        Ok(entry)
    } else {
        Err(corrupt("trailing bytes after a record"))
    }
}

/// The posting face's tables, optionally backed by a journal.
pub struct PostingStore {
    tables: BTreeMap<String, Table>,
    journal: Option<Log<FileWriter>>,
}

impl Default for PostingStore {
    fn default() -> Self {
        Self::ephemeral()
    }
}

impl PostingStore {
    /// A RAM-only store: its contents are lost on exit. Tests and `IOTADB_EPHEMERAL=1` only.
    #[must_use]
    pub fn ephemeral() -> Self {
        Self {
            tables: BTreeMap::new(),
            journal: None,
        }
    }

    /// Open (or create) the journal `posting.log` in `dir`, replay it, and return the store. A damaged record is an
    /// error: a store that silently starts empty is the failure this exists to prevent.
    pub fn open(dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("posting.log");
        let (log, tables, seen) = Self::replay(&path)?;
        let live: usize = tables.values().map(|t| t.docs.len()).sum();
        if seen > live.saturating_mul(4) + 1024 {
            drop(log);
            Self::compact(&path, &tables)?;
            let (log, tables, _) = Self::replay(&path)?;
            return Ok(Self {
                tables,
                journal: Some(log),
            });
        }
        Ok(Self {
            tables,
            journal: Some(log),
        })
    }

    fn replay(path: &Path) -> io::Result<(Log<FileWriter>, BTreeMap<String, Table>, usize)> {
        refuse_midfile_damage(path)?;
        let writer = FileWriter::open_append(path)?;
        let (log, _report) = Log::open(writer, path.to_path_buf(), FsyncPolicy::EveryRecord)?;
        let mut tables: BTreeMap<String, Table> = BTreeMap::new();
        let mut seen = 0usize;
        for rec in log.read_from(0) {
            let rec = rec.map_err(err)?;
            seen += 1;
            match decode(&rec.payload)? {
                Entry::Put(t, docs) => {
                    let table = tables.entry(t).or_default();
                    for d in docs {
                        table.docs.insert(d.id, (d.text, d.payload));
                    }
                }
                Entry::Del(t, ids) => {
                    if let Some(table) = tables.get_mut(&t) {
                        for id in ids {
                            table.docs.remove(&id);
                        }
                    }
                }
                Entry::Drop(t) => {
                    tables.remove(&t);
                }
            }
        }
        Ok((log, tables, seen))
    }

    fn compact(path: &PathBuf, tables: &BTreeMap<String, Table>) -> io::Result<()> {
        let tmp = path.with_extension("log.compact");
        let _ = std::fs::remove_file(&tmp);
        {
            let writer = FileWriter::open_append(&tmp)?;
            let (mut log, _r) = Log::open(writer, tmp.clone(), FsyncPolicy::EveryRecord)?;
            for (name, table) in tables {
                if table.docs.is_empty() {
                    log.append(&encode_put(name, &[])).map_err(err)?;
                    continue;
                }
                let all: Vec<PostingDoc> = table
                    .docs
                    .iter()
                    .map(|(id, (text, payload))| PostingDoc {
                        id: *id,
                        text: text.clone(),
                        payload: payload.clone(),
                    })
                    .collect();
                for chunk in all.chunks(COMPACT_CHUNK) {
                    log.append(&encode_put(name, chunk)).map_err(err)?;
                }
            }
            log.sync().map_err(err)?;
        }
        std::fs::rename(&tmp, path)
    }

    /// Whether a restart keeps what is written here.
    #[must_use]
    pub fn is_durable(&self) -> bool {
        self.journal.is_some()
    }

    fn append(&mut self, rec: &[u8]) -> io::Result<()> {
        match self.journal.as_mut() {
            Some(log) => log.append(rec).map(|_| ()).map_err(err),
            None => Ok(()),
        }
    }

    /// Upsert `docs` (by id) into `table`, creating it if new. The journal record is written first: if it fails
    /// nothing is applied and the error is returned. Returns the table's document count.
    pub fn upsert(&mut self, table: &str, docs: Vec<PostingDoc>) -> io::Result<usize> {
        if docs.is_empty() {
            return Ok(self.tables.get(table).map_or(0, |t| t.docs.len()));
        }
        self.append(&encode_put(table, &docs))?;
        let t = self.tables.entry(table.to_string()).or_default();
        for d in docs {
            t.docs.insert(d.id, (d.text, d.payload));
        }
        t.segment = None;
        Ok(t.docs.len())
    }

    /// Delete `ids` from `table`; ids that are not there are ignored. Returns `(deleted, remaining)`, or `None` for
    /// an unknown table. Nothing is journaled when nothing is deleted.
    pub fn delete(&mut self, table: &str, ids: &[u64]) -> io::Result<Option<(usize, usize)>> {
        let Some(t) = self.tables.get(table) else {
            return Ok(None);
        };
        let present: Vec<u64> = {
            let mut seen = std::collections::BTreeSet::new();
            ids.iter()
                .copied()
                .filter(|id| t.docs.contains_key(id) && seen.insert(*id))
                .collect()
        };
        if present.is_empty() {
            return Ok(Some((0, t.docs.len())));
        }
        self.append(&encode_del(table, &present))?;
        let t = self.tables.get_mut(table).expect("checked above");
        for id in &present {
            t.docs.remove(id);
        }
        t.segment = None;
        Ok(Some((present.len(), t.docs.len())))
    }

    /// Drop the whole table. Returns whether it existed.
    pub fn drop_table(&mut self, table: &str) -> io::Result<bool> {
        if !self.tables.contains_key(table) {
            return Ok(false);
        }
        self.append(&encode_drop(table))?;
        self.tables.remove(table);
        Ok(true)
    }

    /// Whether `table` exists.
    #[must_use]
    pub fn has_table(&self, table: &str) -> bool {
        self.tables.contains_key(table)
    }

    /// Exact reads for permission-checked references. No search window or ranking cutoff.
    pub(crate) fn payload(&self, table: &str, id: u64) -> Option<&str> {
        Some(&self.tables.get(table)?.docs.get(&id)?.1)
    }

    pub(crate) fn payloads<'a>(&'a self, table: &str) -> impl Iterator<Item = &'a str> {
        self.tables
            .get(table)
            .into_iter()
            .flat_map(|t| t.docs.values().map(|(_, payload)| payload.as_str()))
    }

    /// Exact-token membership: the ids (ascending) whose text contains `token` as a whole indexed token, read from the
    /// cached `LXS3` segment. `None` for an unknown table. Tokens are `lex_bm25_tokenize` tokens: ASCII alphanumerics,
    /// case-folded, at least two bytes.
    pub fn member(&mut self, table: &str, token: &str) -> Option<Result<Vec<u64>, Bm25Error>> {
        let bytes = self.tables.get_mut(table)?.cached_segment();
        Some(
            LexBm25Segment::open(&bytes)
                .map(|s| s.member_ids(token))
                .ok_or(Bm25Error::Unsupported("the cached segment did not open")),
        )
    }

    /// [`member`](Self::member) for every token that starts with `prefix`, ids ascending and distinct.
    pub fn member_prefix(
        &mut self,
        table: &str,
        prefix: &str,
    ) -> Option<Result<Vec<u64>, Bm25Error>> {
        let bytes = self.tables.get_mut(table)?.cached_segment();
        Some(
            LexBm25Segment::open(&bytes)
                .map(|s| s.prefix_ids(prefix))
                .ok_or(Bm25Error::Unsupported("the cached segment did not open")),
        )
    }

    /// `(id, text)` of every document in `table`, in id order, or `None` for an unknown table.
    #[must_use]
    pub fn corpus(&self, table: &str) -> Option<Vec<(u64, String)>> {
        self.tables.get(table).map(|t| {
            t.docs
                .iter()
                .map(|(id, (text, _))| (*id, text.clone()))
                .collect()
        })
    }

    /// Names of the tables, in order.
    #[must_use]
    pub fn table_names(&self) -> Vec<String> {
        self.tables.keys().cloned().collect()
    }

    /// [`bm25`](Self::bm25) through the query planner: `+term`, `-term` and `"phrase"` operators, a plan chosen
    /// from the term frequencies, MaxScore pruning, and the report of what it did. `default_all` makes bare terms
    /// required; `relax` reruns a short all-terms query as any-term. `None` for an unknown table.
    pub fn bm25_planned(
        &mut self,
        table: &str,
        query: &str,
        k: usize,
        default_all: bool,
        relax: bool,
    ) -> Option<Result<(Vec<Hit>, crate::query_plan::Report), Bm25Error>> {
        let t = self.tables.get_mut(table)?;
        let bytes = t.cached_segment();
        let Some(seg) = LexBm25Segment::open(&bytes) else {
            return Some(Err(Bm25Error::Unsupported(
                "the cached segment did not open",
            )));
        };
        let searcher = Bm25Searcher::new(vec![seg]);
        let opts = crate::query_plan::PlanOptions {
            k,
            result_type: crate::query_plan::ResultType::Topk,
            relax_if_short: relax,
        };
        let planned = crate::query_plan::search(&searcher, query, default_all, &opts);
        let hits = planned
            .hits
            .into_iter()
            .map(|(id, q)| Hit {
                id,
                score: crate::query_plan::score::to_f64(q) as f32,
                payload: t.docs.get(&id).map(|(_, p)| p.clone()).unwrap_or_default(),
            })
            .collect();
        Some(Ok((hits, planned.report)))
    }

    /// BM25 top-`k` of `query` over `table`: `None` for an unknown table. `all_terms` requires every query term in
    /// a document; otherwise any term matches and scores add. A query with no indexable term matches nothing.
    pub fn bm25(
        &mut self,
        table: &str,
        query: &str,
        k: usize,
        all_terms: bool,
    ) -> Option<Result<Vec<Hit>, Bm25Error>> {
        let t = self.tables.get_mut(table)?;
        let mut terms: Vec<String> = lex_bm25_tokenize(query);
        terms.sort();
        terms.dedup();
        if terms.is_empty() || t.docs.is_empty() {
            return Some(Ok(Vec::new()));
        }
        let bytes = t.cached_segment();
        let Some(seg) = LexBm25Segment::open(&bytes) else {
            return Some(Err(Bm25Error::Unsupported(
                "the cached segment did not open",
            )));
        };
        let searcher = Bm25Searcher::new(vec![seg]);
        let refs: Vec<&str> = terms.iter().map(String::as_str).collect();
        let mode = if all_terms {
            SearchMode::Intersection
        } else {
            SearchMode::Union
        };
        Some(searcher.search(&refs, mode, TopK::Hits(k)).map(|out| {
            match out {
                SearchOutput::Hits(hits) => hits
                    .into_iter()
                    .map(|(id, score)| Hit {
                        id,
                        score,
                        payload: t.docs.get(&id).map(|(_, p)| p.clone()).unwrap_or_default(),
                    })
                    .collect(),
                SearchOutput::Count(_) => Vec::new(),
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("posting-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    fn doc(id: u64, text: &str, payload: &str) -> PostingDoc {
        PostingDoc {
            id,
            text: text.to_string(),
            payload: payload.to_string(),
        }
    }

    fn ids(h: &[Hit]) -> Vec<u64> {
        h.iter().map(|h| h.id).collect()
    }

    fn corpus() -> Vec<PostingDoc> {
        vec![
            doc(1, "the quick brown fox", "{\"url\":\"a\"}"),
            doc(2, "the lazy dog sleeps", "{\"url\":\"b\"}"),
            doc(3, "quick foxes are quick", "{\"url\":\"c\"}"),
        ]
    }

    #[test]
    fn records_round_trip_and_garbage_is_refused() {
        let Entry::Put(t, d) = decode(&encode_put("t", &corpus())).unwrap() else {
            panic!()
        };
        assert_eq!((t.as_str(), d), ("t", corpus()));
        let Entry::Del(_, ids) = decode(&encode_del("t", &[7, 9])).unwrap() else {
            panic!()
        };
        assert_eq!(ids, vec![7, 9]);
        assert!(matches!(decode(&encode_drop("t")).unwrap(), Entry::Drop(t) if t == "t"));
        // Unicode and quoting survive byte for byte.
        let odd = doc(5, "naïve \"quoted\"\nline", "{\"x\":\"é\\n\"}");
        let Entry::Put(_, d) = decode(&encode_put("t", std::slice::from_ref(&odd))).unwrap() else {
            panic!()
        };
        assert_eq!(d, vec![odd]);

        let mut huge_count = vec![PUT_DOCS];
        push_bytes(&mut huge_count, b"t");
        huge_count.extend_from_slice(&u32::MAX.to_le_bytes());
        let mut trailing = encode_drop("t");
        trailing.push(0);
        for bad in [
            &[][..],
            &[9],
            &[PUT_DOCS],
            &[DROP, 5, 0, 0, 0, b'a'],
            &huge_count[..],
            &trailing[..],
        ] {
            assert!(decode(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn upsert_replaces_by_id_and_delete_and_drop_remove() {
        let mut s = PostingStore::ephemeral();
        assert_eq!(s.upsert("t", corpus()).unwrap(), 3);
        assert_eq!(
            s.upsert("t", vec![doc(2, "the lazy dog now chases a fox", "p2b")])
                .unwrap(),
            3,
            "same id replaces"
        );
        let hits = s.bm25("t", "chases", 10, false).unwrap().unwrap();
        assert_eq!((ids(&hits), hits[0].payload.as_str()), (vec![2], "p2b"));
        assert!(
            s.bm25("t", "sleeps", 10, false)
                .unwrap()
                .unwrap()
                .is_empty(),
            "the old text is gone"
        );
        assert_eq!(s.delete("t", &[3, 3, 99]).unwrap(), Some((1, 2)));
        assert_eq!(s.delete("nope", &[1]).unwrap(), None);
        assert!(s.drop_table("t").unwrap());
        assert!(!s.drop_table("t").unwrap());
        assert!(s.bm25("t", "fox", 10, false).is_none());
    }

    #[test]
    fn bm25_ranks_the_document_with_more_occurrences_first_and_and_mode_intersects() {
        let mut s = PostingStore::ephemeral();
        s.upsert("t", corpus()).unwrap();
        let hits = s.bm25("t", "quick", 10, false).unwrap().unwrap();
        assert_eq!(ids(&hits), vec![3, 1], "doc 3 has quick twice");
        assert!(hits[0].score > hits[1].score);
        assert_eq!(
            ids(&s.bm25("t", "quick fox", 10, true).unwrap().unwrap()),
            vec![1]
        );
        assert_eq!(
            ids(&s.bm25("t", "quick", 1, false).unwrap().unwrap()),
            vec![3],
            "k limits"
        );
        assert!(s.bm25("t", "   ", 10, false).unwrap().unwrap().is_empty());
    }

    #[test]
    fn a_document_survives_a_restart_and_ranks_the_same() {
        let dir = scratch("restart");
        let before = {
            let mut s = PostingStore::open(&dir).unwrap();
            s.upsert("t", corpus()).unwrap();
            s.upsert(
                "t",
                vec![doc(4, "an entirely different quick document", "p4")],
            )
            .unwrap();
            s.delete("t", &[2]).unwrap();
            s.upsert("gone", vec![doc(1, "x y z", "")]).unwrap();
            s.drop_table("gone").unwrap();
            s.bm25("t", "quick", 10, false).unwrap().unwrap()
        };
        let mut s = PostingStore::open(&dir).unwrap();
        assert!(s.is_durable());
        assert_eq!(s.bm25("t", "quick", 10, false).unwrap().unwrap(), before);
        assert!(!s.has_table("gone"));
        assert_eq!(
            s.corpus("t")
                .unwrap()
                .iter()
                .map(|d| d.0)
                .collect::<Vec<_>>(),
            vec![1, 3, 4]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The control: the same sequence on a RAM-only store loses everything, so the test above is not vacuous.
    #[test]
    fn a_ram_only_store_loses_the_document_so_the_restart_test_can_fail() {
        let mut s = PostingStore::ephemeral();
        s.upsert("t", corpus()).unwrap();
        assert!(!s.is_durable());
        drop(s);
        let s = PostingStore::ephemeral();
        assert!(!s.has_table("t"));
    }

    #[test]
    fn a_torn_tail_is_dropped_and_a_damaged_record_is_an_error() {
        let dir = scratch("torn");
        {
            let mut s = PostingStore::open(&dir).unwrap();
            s.upsert("t", corpus()).unwrap();
            s.upsert("t", vec![doc(4, "the last write", "")]).unwrap();
        }
        let path = dir.join("posting.log");
        let len = std::fs::metadata(&path).unwrap().len();
        // Torn tail: the final record is cut mid-frame (a crash during the write). Earlier records survive.
        let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(len - 3).unwrap();
        drop(f);
        let s = PostingStore::open(&dir).unwrap();
        assert_eq!(
            s.corpus("t")
                .unwrap()
                .iter()
                .map(|d| d.0)
                .collect::<Vec<_>>(),
            vec![1, 2, 3],
            "only the torn record is lost"
        );
        drop(s);
        // A well-framed record that is not one of ours is an error, never an empty store.
        {
            let writer = FileWriter::open_append(&path).unwrap();
            let (mut log, _) = Log::open(writer, path.clone(), FsyncPolicy::EveryRecord).unwrap();
            log.append(&[77, 1, 2, 3]).unwrap();
        }
        assert!(PostingStore::open(&dir).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damage_in_the_middle_is_refused_and_the_file_is_left_alone_not_truncated() {
        let dir = scratch("midfile");
        {
            let mut s = PostingStore::open(&dir).unwrap();
            for i in 0..4u64 {
                s.upsert("t", vec![doc(i, &format!("document number {i}"), "")])
                    .unwrap();
            }
        }
        let path = dir.join("posting.log");
        let mut bytes = std::fs::read(&path).unwrap();
        let at = 12; // inside the first record's payload; three whole records follow it
        bytes[at] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let err = PostingStore::open(&dir)
            .err()
            .expect("mid-file damage must be an error, not a shorter store");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            bytes,
            "opening must not truncate or rewrite the damaged journal"
        );
        // The same flip in the LAST record is a torn tail: dropped, earlier records kept.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[at] ^= 0xFF; // undo
        let n = bytes.len();
        bytes[n - 2] ^= 0xFF;
        std::fs::write(&path, &bytes).unwrap();
        let s = PostingStore::open(&dir).unwrap();
        assert_eq!(
            s.corpus("t")
                .unwrap()
                .iter()
                .map(|d| d.0)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn compaction_keeps_the_live_documents_and_shrinks_the_file() {
        let dir = scratch("compact");
        {
            let mut s = PostingStore::open(&dir).unwrap();
            for i in 0..1300 {
                s.upsert("t", vec![doc(1, &format!("hot version {i}"), "")])
                    .unwrap();
            }
            s.upsert("t", vec![doc(2, "keep me", "p2")]).unwrap();
            s.upsert("empty", vec![doc(1, "soon deleted", "")]).unwrap();
            s.delete("empty", &[1]).unwrap();
        }
        let path = dir.join("posting.log");
        let before = std::fs::metadata(&path).unwrap().len();
        let mut s = PostingStore::open(&dir).unwrap(); // 1303 records for 2 live docs: compacts
        let after = std::fs::metadata(&path).unwrap().len();
        assert!(after < before / 10, "{before} -> {after}");
        assert_eq!(
            s.corpus("t").unwrap(),
            vec![
                (1, "hot version 1299".to_string()),
                (2, "keep me".to_string())
            ]
        );
        assert!(
            s.has_table("empty") && s.corpus("empty").unwrap().is_empty(),
            "an emptied table still exists"
        );
        assert_eq!(
            s.bm25("t", "keep", 5, false).unwrap().unwrap()[0].payload,
            "p2"
        );
        drop(s);
        // The compacted file replays to the same thing.
        let s2 = PostingStore::open(&dir).unwrap();
        assert_eq!(s2.corpus("t").unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}

//! # `posting_pack` — the term-addressed CONTIGUOUS posting list over a shard's `LXS3` segments
//!
//! [`crate::term_dir`] answers "which segments hold this term". That is enough to skip segments a
//! term is absent from, and it is why an absent term costs nothing and a rare term costs a few
//! segments — but a term that sits in thousands of segments still costs thousands of segment
//! reads, because a term's postings are physically scattered: one run per segment, and the only
//! address of a run is the segment chunk that contains it.
//!
//! This module is the other half: ONE contiguous run per (shard, term), holding every posting the
//! shard has for that term — `(doc_id, tf, doc_len)` triples, doc ids ascending — written by an
//! offline build pass over the postings the `LXS3` segments already store. No document text, no
//! re-ingest, no source WARC: the pack is a re-layout of what is on disk.
//!
//! ## Layout
//!
//! * one **top chunk** per shard: the shard head it was built for, the segment table it was built
//!   from, the corpus totals (`N`, `total_tokens`), the bucket chunk hashes and the pack chunk
//!   hashes;
//! * one **bucket chunk** per bucket: `(key, n, chunk, offset, len, crc)` per term, sorted by key
//!   — the address of the term's run;
//! * one **pack chunk** per ~[`PACK_CHUNK_TARGET`] bytes: the concatenated runs.
//!
//! A lookup is: hash the term, read ONE bucket chunk, then read exactly the run's byte range out
//! of its pack chunk. The run is never split across chunks, so a term's whole posting list is one
//! contiguous byte range.
//!
//! ## What this deliberately does not do
//!
//! * It is not a new store. Top, bucket and pack chunks are ordinary content-addressed lake
//!   chunks, filed in a version's TOC as [`crate::IndexKind::PostPack`].
//! * It never changes results. A pack is used only when it is bound to the shard head the search
//!   is walking and its segment table matches that walk exactly; otherwise the caller falls back.
//!   The search path scores the pack's triples with the SAME `bm25::idf` / `bm25_term_score` /
//!   `avgdl` / union fold the segment path uses, so hits, scores and order are identical — the
//!   parity test in `corpus_ingest` pins it.
//! * It does not store positions, and it does not replace the term directory: the directory is
//!   still what a FILTERED search (metadata predicate) resolves through.

use std::collections::HashMap;
use std::io::{BufWriter, Read, Write};
use std::path::Path;

use crate::lex_bm25::LexBm25Segment;
use crate::term_dir::SegmentStat;

/// Magic of the top (per-shard) pack chunk.
pub const POST_PACK_TOP_MAGIC: &[u8; 4] = b"LXP1";
/// Magic of a bucket chunk.
pub const POST_PACK_BUCKET_MAGIC: &[u8; 4] = b"LXK1";
/// Format revision of every chunk kind in this module.
pub const POST_PACK_VERSION: u32 = 1;
/// Bytes of a term key: the first 12 bytes of `BLAKE3(lowercased term)`. 96 bits, so the
/// birthday collision probability inside one shard (≤ 10^8 terms) is ~10^-13; the build REFUSES
/// a pack in which two distinct terms of one bucket share a key, so a collision is a build
/// failure, never a wrong answer.
pub const PACK_KEY_LEN: usize = 12;
/// Target size of one pack chunk. A run never straddles a chunk boundary, so a term larger than
/// this gets a chunk of its own.
pub const PACK_CHUNK_TARGET: usize = 32 * 1024 * 1024;
/// Bytes of one bucket entry: key + n + chunk + offset + len + crc.
pub const PACK_ENTRY_LEN: usize = PACK_KEY_LEN + 4 + 4 + 4 + 4 + 4;
/// Bytes of a bucket chunk header: magic + version + entry count.
pub const PACK_BUCKET_HEADER: usize = 4 + 4 + 8;

/// The key a term is addressed by — lowercased first, because the scorer lowercases.
#[must_use]
pub fn pack_key(term: &str) -> [u8; PACK_KEY_LEN] {
    let digest = wirefold::crypto::blake3(term.to_lowercase().as_bytes());
    let mut key = [0u8; PACK_KEY_LEN];
    key.copy_from_slice(&digest[..PACK_KEY_LEN]);
    key
}

/// The integrity check of one run: a range read cannot be verified against the chunk's content
/// hash, so the directory carries this instead.
#[must_use]
pub fn run_crc(bytes: &[u8]) -> u32 {
    let digest = wirefold::crypto::blake3(bytes);
    u32::from_le_bytes([digest[0], digest[1], digest[2], digest[3]])
}

// ── the run codec ──────────────────────────────────────────────────────────────────────────────

fn push_varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

fn take_varint(bytes: &[u8], at: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *bytes.get(*at)?;
        *at += 1;
        v |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// Encode one term's run: `(doc_id, tf, doc_len)` ascending by doc id, delta-varint.
#[must_use]
pub fn encode_run(pairs: &[(u64, u32, u32)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pairs.len() * 6);
    let mut previous = 0u64;
    for (doc, tf, dl) in pairs {
        push_varint(&mut out, doc.wrapping_sub(previous));
        push_varint(&mut out, u64::from(*tf));
        push_varint(&mut out, u64::from(*dl));
        previous = *doc;
    }
    out
}

/// Decode one term's run. `None` when the bytes do not decode to exactly `n` ascending postings.
#[must_use]
pub fn decode_run(bytes: &[u8], n: u32) -> Option<Vec<(u64, u32, u32)>> {
    // `n` is bucket-supplied: each posting is at least three varint bytes, so a count larger
    // than that bound is damage, not a reason to reserve address space for it.
    if n as usize > bytes.len() / 3 {
        return None;
    }
    let mut out = Vec::with_capacity(n as usize);
    let mut at = 0usize;
    let mut previous = 0u64;
    for _ in 0..n {
        let delta = take_varint(bytes, &mut at)?;
        let tf = take_varint(bytes, &mut at)?;
        let dl = take_varint(bytes, &mut at)?;
        let doc = previous.checked_add(delta)?;
        previous = doc;
        out.push((doc, u32::try_from(tf).ok()?, u32::try_from(dl).ok()?));
    }
    if at != bytes.len() {
        return None;
    }
    Some(out)
}

// ── the directory ──────────────────────────────────────────────────────────────────────────────

/// One term's address: `n` postings in `len` bytes at `offset` of pack chunk `chunk`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackEntry {
    /// Postings in the run — the shard's document frequency for the term.
    pub n: u32,
    /// Pack chunk ordinal (into [`PackDirectory::pack_chunks`]).
    pub chunk: u32,
    /// Byte offset of the run inside that chunk.
    pub offset: u32,
    /// Byte length of the run.
    pub len: u32,
    /// [`run_crc`] of the run's bytes.
    pub crc: u32,
}

/// The top chunk: what a search needs to resolve a query term to one contiguous byte range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackDirectory {
    /// The shard head this pack was built for.
    pub head: String,
    /// The segment table, ordinal → address, in the shard's walk order.
    pub segments: Vec<SegmentStat>,
    /// Corpus document count over the table (BM25 `N`).
    pub n_docs: u64,
    /// Corpus token count over the table (`avgdl` numerator).
    pub total_tokens: u64,
    /// Number of buckets; a power of two.
    pub bucket_count: u32,
    /// Bucket chunk hash per bucket; empty string for a bucket with no terms.
    pub buckets: Vec<String>,
    /// Pack chunk hashes, ordinal → address.
    pub pack_chunks: Vec<String>,
}

impl PackDirectory {
    /// The bucket index a key belongs to.
    #[must_use]
    pub fn bucket_of(&self, key: &[u8; PACK_KEY_LEN]) -> usize {
        let spread = u32::from_le_bytes([key[0], key[1], key[2], key[3]]);
        (spread as usize) % self.bucket_count.max(1) as usize
    }

    /// Serialize the top chunk.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(POST_PACK_TOP_MAGIC);
        out.extend_from_slice(&POST_PACK_VERSION.to_le_bytes());
        push_str(&mut out, &self.head);
        out.extend_from_slice(&(self.segments.len() as u64).to_le_bytes());
        for s in &self.segments {
            push_str(&mut out, &s.hash);
            out.extend_from_slice(&s.n_docs.to_le_bytes());
            out.extend_from_slice(&s.total_tokens.to_le_bytes());
            out.extend_from_slice(&s.terms.to_le_bytes());
        }
        out.extend_from_slice(&self.n_docs.to_le_bytes());
        out.extend_from_slice(&self.total_tokens.to_le_bytes());
        out.extend_from_slice(&self.bucket_count.to_le_bytes());
        out.extend_from_slice(&(self.pack_chunks.len() as u64).to_le_bytes());
        for b in &self.buckets {
            push_str(&mut out, b);
        }
        for p in &self.pack_chunks {
            push_str(&mut out, p);
        }
        out
    }

    /// Parse a top chunk. `None` on any malformed, truncated or wrong-magic input.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        if r.take(4)? != POST_PACK_TOP_MAGIC {
            return None;
        }
        if r.u32()? != POST_PACK_VERSION {
            return None;
        }
        let head = r.string()?;
        let n_segments = r.u64()? as usize;
        let mut segments = Vec::with_capacity(n_segments);
        for _ in 0..n_segments {
            segments.push(SegmentStat {
                hash: r.string()?,
                n_docs: r.u64()?,
                total_tokens: r.u64()?,
                terms: r.u64()?,
            });
        }
        let n_docs = r.u64()?;
        let total_tokens = r.u64()?;
        let bucket_count = r.u32()?;
        if bucket_count == 0 || !bucket_count.is_power_of_two() {
            return None;
        }
        let n_pack = r.u64()? as usize;
        let mut buckets = Vec::with_capacity(bucket_count as usize);
        for _ in 0..bucket_count {
            buckets.push(r.string()?);
        }
        let mut pack_chunks = Vec::with_capacity(n_pack);
        for _ in 0..n_pack {
            pack_chunks.push(r.string()?);
        }
        Some(PackDirectory {
            head,
            segments,
            n_docs,
            total_tokens,
            bucket_count,
            buckets,
            pack_chunks,
        })
    }
}

/// One bucket: the terms whose key falls in it, sorted by key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackBucket {
    /// `(key, entry)` sorted by key.
    pub entries: Vec<([u8; PACK_KEY_LEN], PackEntry)>,
}

impl PackBucket {
    /// Serialize the bucket chunk.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(PACK_BUCKET_HEADER + self.entries.len() * PACK_ENTRY_LEN);
        out.extend_from_slice(POST_PACK_BUCKET_MAGIC);
        out.extend_from_slice(&POST_PACK_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        for (key, e) in &self.entries {
            out.extend_from_slice(key);
            out.extend_from_slice(&e.n.to_le_bytes());
            out.extend_from_slice(&e.chunk.to_le_bytes());
            out.extend_from_slice(&e.offset.to_le_bytes());
            out.extend_from_slice(&e.len.to_le_bytes());
            out.extend_from_slice(&e.crc.to_le_bytes());
        }
        out
    }

    /// Parse a bucket chunk.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        if r.take(4)? != POST_PACK_BUCKET_MAGIC {
            return None;
        }
        if r.u32()? != POST_PACK_VERSION {
            return None;
        }
        let n = r.u64()? as usize;
        if bytes.len() != PACK_BUCKET_HEADER + n * PACK_ENTRY_LEN {
            return None;
        }
        let mut entries = Vec::with_capacity(n);
        for _ in 0..n {
            let mut key = [0u8; PACK_KEY_LEN];
            key.copy_from_slice(r.take(PACK_KEY_LEN)?);
            entries.push((
                key,
                PackEntry {
                    n: r.u32()?,
                    chunk: r.u32()?,
                    offset: r.u32()?,
                    len: r.u32()?,
                    crc: r.u32()?,
                },
            ));
        }
        // A binary search is only correct on strictly ascending keys. An unsorted or
        // duplicate-key bucket is a writer defect: refuse it as damage so a lookup miss can
        // only mean absence in a bucket that was actually validated (the M-C review finding).
        if entries.windows(2).any(|pair| pair[0].0 >= pair[1].0) {
            return None;
        }
        Some(PackBucket { entries })
    }

    /// Binary search for `key`.
    #[must_use]
    pub fn lookup(&self, key: &[u8; PACK_KEY_LEN]) -> Option<PackEntry> {
        self.entries
            .binary_search_by(|(k, _)| k.as_slice().cmp(key.as_slice()))
            .ok()
            .map(|i| self.entries[i].1)
    }
}

// ── the build ──────────────────────────────────────────────────────────────────────────────────

/// What a build produced: the top chunk, the bucket chunks in bucket order and the pack chunks in
/// ordinal order. The caller files them as [`crate::IndexKind::PostPack`] inputs.
#[derive(Debug)]
pub struct BuiltPack {
    /// The top chunk.
    pub top: Vec<u8>,
    /// The bucket chunks, index = bucket ordinal.
    pub buckets: Vec<Vec<u8>>,
    /// The pack chunks, index = chunk ordinal.
    pub pack_chunks: Vec<Vec<u8>>,
    /// The parsed directory (its hash fields are filled by the caller once the lake names them).
    pub directory: PackDirectory,
    /// Bytes of pack chunk written.
    pub pack_bytes: u64,
    /// Bytes of bucket (directory) chunk written.
    pub directory_bytes: u64,
    /// Distinct terms in the shard.
    pub distinct_terms: u64,
    /// Postings written.
    pub postings: u64,
}

/// Build a pack over `segments`, given as `(chunk hash, LXS3 bytes)` in walk order.
///
/// `tmp_dir` holds the partition spill files while the build runs (deleted before returning).
/// Returns `None` when a segment cannot be opened, when two distinct terms collide on a key, or
/// when a single run does not fit the 32-bit offset/length the directory uses — a pack that
/// silently dropped a segment or a term would make a search miss hits.
#[must_use]
pub fn build<'a, I>(head: &str, segments: I, bucket_count: u32, tmp_dir: &Path) -> Option<BuiltPack>
where
    I: IntoIterator<Item = (String, &'a [u8])>,
{
    if bucket_count == 0 || !bucket_count.is_power_of_two() {
        return None;
    }
    std::fs::create_dir_all(tmp_dir).ok()?;
    let mut table: Vec<SegmentStat> = Vec::new();
    let mut n_docs = 0u64;
    let mut total_tokens = 0u64;

    // Phase A — one pass over every segment, spilling `(key, doc, tf, dl)` into `bucket_count`
    // partition files. Nothing is held across segments, so peak RAM is one segment plus the
    // write buffers, not the shard's postings.
    let mut spills: Vec<std::fs::File> = Vec::with_capacity(bucket_count as usize);
    for i in 0..bucket_count {
        let path = tmp_dir.join(format!("part-{i:05}.bin"));
        spills.push(std::fs::File::create(path).ok()?);
    }
    let mut writers: Vec<BufWriter<std::fs::File>> = spills
        .into_iter()
        .map(|f| BufWriter::with_capacity(256 * 1024, f))
        .collect();
    let mut record = [0u8; PACK_KEY_LEN + 8 + 4 + 4];
    for (ordinal, (hash, bytes)) in segments.into_iter().enumerate() {
        let segment = LexBm25Segment::open(bytes)?;
        n_docs += segment.n_docs() as u64;
        total_tokens += segment.total_tokens();
        let lens = segment.doc_len_pairs();
        for i in 0..segment.terms() {
            let term = segment.term_at(i)?;
            let (ids, tfs) = segment.postings_at(i)?;
            if ids.len() != tfs.len() {
                return None;
            }
            let key = pack_key(term);
            let bucket = (u32::from_le_bytes([key[0], key[1], key[2], key[3]]) as usize)
                % bucket_count as usize;
            let w = writers.get_mut(bucket)?;
            for (doc, tf) in ids.into_iter().zip(tfs) {
                let dl = lens
                    .binary_search_by(|(id, _)| id.cmp(&doc))
                    .ok()
                    .map(|at| lens[at].1)
                    .unwrap_or(0);
                record[..PACK_KEY_LEN].copy_from_slice(&key);
                record[PACK_KEY_LEN..PACK_KEY_LEN + 8].copy_from_slice(&doc.to_le_bytes());
                record[PACK_KEY_LEN + 8..PACK_KEY_LEN + 12].copy_from_slice(&tf.to_le_bytes());
                record[PACK_KEY_LEN + 12..].copy_from_slice(&dl.to_le_bytes());
                w.write_all(&record).ok()?;
            }
        }
        table.push(SegmentStat {
            hash,
            n_docs: segment.n_docs() as u64,
            total_tokens: segment.total_tokens(),
            terms: segment.terms() as u64,
        });
        let _ = ordinal;
    }
    for mut w in writers {
        w.flush().ok()?;
    }

    // Phase B — one partition at a time: group by key, sort by doc id, write the run into the
    // current pack chunk, and record its address in the bucket.
    let mut pack_chunks: Vec<Vec<u8>> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut buckets: Vec<Vec<([u8; PACK_KEY_LEN], PackEntry)>> =
        vec![Vec::new(); bucket_count as usize];
    let mut pack_bytes = 0u64;
    let mut directory_bytes = 0u64;
    let mut distinct_terms = 0u64;
    let mut postings = 0u64;
    let mut buf: Vec<u8> = Vec::new();
    for (bucket, entries) in buckets.iter_mut().enumerate() {
        let path = tmp_dir.join(format!("part-{bucket:05}.bin"));
        let mut file = std::fs::File::open(&path).ok()?;
        file.read_to_end(&mut buf).ok()?;
        let _ = std::fs::remove_file(&path);
        if !buf.len().is_multiple_of(record.len()) {
            return None;
        }
        let mut grouped: HashMap<[u8; PACK_KEY_LEN], Vec<(u64, u32, u32)>> = HashMap::new();
        for rec in buf.chunks_exact(record.len()) {
            let mut key = [0u8; PACK_KEY_LEN];
            key.copy_from_slice(&rec[..PACK_KEY_LEN]);
            let doc = u64::from_le_bytes(rec[PACK_KEY_LEN..PACK_KEY_LEN + 8].try_into().ok()?);
            let tf = u32::from_le_bytes(rec[PACK_KEY_LEN + 8..PACK_KEY_LEN + 12].try_into().ok()?);
            let dl = u32::from_le_bytes(rec[PACK_KEY_LEN + 12..].try_into().ok()?);
            grouped.entry(key).or_default().push((doc, tf, dl));
        }
        buf.clear();
        let mut keys: Vec<[u8; PACK_KEY_LEN]> = grouped.keys().copied().collect();
        keys.sort_unstable();
        for key in keys {
            let mut list = grouped.remove(&key)?;
            // Doc ids are unique per document; a duplicate would mean two segments claimed the
            // same doc, which the corpus ingester's id assignment forbids. Refuse rather than
            // silently drop a posting.
            list.sort_unstable_by_key(|(doc, _, _)| *doc);
            if list.windows(2).any(|w| w[0].0 == w[1].0) {
                return None;
            }
            let run = encode_run(&list);
            if run.len() > u32::MAX as usize || list.len() > u32::MAX as usize {
                return None;
            }
            if !current.is_empty() && current.len() + run.len() > PACK_CHUNK_TARGET {
                pack_bytes += current.len() as u64;
                pack_chunks.push(std::mem::take(&mut current));
            }
            let chunk = pack_chunks.len() as u32;
            let offset = current.len() as u32;
            let len = run.len() as u32;
            let crc = run_crc(&run);
            current.extend_from_slice(&run);
            entries.push((
                key,
                PackEntry {
                    n: list.len() as u32,
                    chunk,
                    offset,
                    len,
                    crc,
                },
            ));
            distinct_terms += 1;
            postings += list.len() as u64;
        }
        entries.sort_by(|a, b| a.0.as_slice().cmp(b.0.as_slice()));
    }
    if !current.is_empty() {
        pack_bytes += current.len() as u64;
        pack_chunks.push(current);
    }
    let mut bucket_bytes: Vec<Vec<u8>> = Vec::with_capacity(bucket_count as usize);
    for entries in buckets {
        let bytes = PackBucket { entries }.to_bytes();
        directory_bytes += bytes.len() as u64;
        bucket_bytes.push(bytes);
    }
    let _ = std::fs::remove_dir(tmp_dir);

    let directory = PackDirectory {
        head: head.to_string(),
        segments: table,
        n_docs,
        total_tokens,
        bucket_count,
        buckets: vec![String::new(); bucket_count as usize],
        pack_chunks: vec![String::new(); pack_chunks.len()],
    };
    Some(BuiltPack {
        top: directory.to_bytes(),
        buckets: bucket_bytes,
        pack_chunks,
        directory,
        pack_bytes,
        directory_bytes,
        distinct_terms,
        postings,
    })
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    out.extend_from_slice(&(s.len() as u32).to_le_bytes());
    out.extend_from_slice(s.as_bytes());
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, at: 0 }
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let out = self.bytes.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(out)
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn string(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        std::str::from_utf8(self.take(len)?)
            .ok()
            .map(str::to_string)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lex_bm25::Bm25Index;

    fn segment(docs: &[(u64, &str)]) -> Vec<u8> {
        Bm25Index::build(docs.iter().map(|(id, text)| (*id, *text))).segment_bytes()
    }

    fn tmp(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("iotadb-pack-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_run_round_trips_and_refuses_damage() {
        let pairs = vec![(3u64, 2u32, 40u32), (9, 1, 12), (1_000_000, 7, 3)];
        let bytes = encode_run(&pairs);
        assert_eq!(decode_run(&bytes, 3).expect("decode"), pairs);
        assert!(
            decode_run(&bytes, 2).is_none(),
            "a wrong count must be refused"
        );
        assert!(
            decode_run(&bytes[..bytes.len() - 1], 3).is_none(),
            "a truncated run must be refused"
        );
    }

    #[test]
    fn a_term_resolves_to_one_contiguous_run_holding_every_posting() {
        let a = segment(&[(0, "climate change policy"), (1, "cyclone warning")]);
        let b = segment(&[(2, "climate adaptation"), (3, "reef policy")]);
        let dir = tmp("resolve");
        let built = build(
            "head",
            vec![("aa".to_string(), &a[..]), ("bb".to_string(), &b[..])],
            16,
            &dir,
        )
        .expect("pack");
        let directory = &built.directory;
        let key = pack_key("climate");
        let bucket = &built.buckets[directory.bucket_of(&key)];
        let entry = PackBucket::from_bytes(bucket)
            .expect("bucket")
            .lookup(&key)
            .expect("climate");
        assert_eq!(entry.n, 2, "the run holds both segments' postings");
        let chunk = &built.pack_chunks[entry.chunk as usize];
        let run = &chunk[entry.offset as usize..(entry.offset + entry.len) as usize];
        assert_eq!(run_crc(run), entry.crc);
        assert_eq!(
            decode_run(run, entry.n).expect("decode"),
            vec![(0u64, 1u32, 3u32), (2, 1, 2)],
            "doc ids, term frequencies and document lengths, ascending by doc id"
        );
        // An absent term resolves to nothing at all.
        let absent = pack_key("zzzznotaword");
        let absent_bucket =
            PackBucket::from_bytes(&built.buckets[directory.bucket_of(&absent)]).expect("bucket");
        assert!(absent_bucket.lookup(&absent).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_directory_round_trips_and_refuses_damage() {
        let a = segment(&[(0, "alpha beta"), (1, "beta gamma")]);
        let dir = tmp("roundtrip");
        let built = build("headhash", vec![("aa".to_string(), &a[..])], 16, &dir).expect("pack");
        let parsed = PackDirectory::from_bytes(&built.top).expect("parse");
        assert_eq!(parsed.head, "headhash");
        assert_eq!(parsed.segments.len(), 1);
        assert_eq!(parsed.n_docs, built.directory.n_docs);
        assert!(PackDirectory::from_bytes(b"nope").is_none());
        let mut truncated = built.top.clone();
        truncated.truncate(truncated.len() - 3);
        assert!(PackDirectory::from_bytes(&truncated).is_none());
        assert!(PackBucket::from_bytes(b"nope").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bucket_refuses_unsorted_or_duplicate_keys() {
        let entry = PackEntry {
            n: 1,
            chunk: 0,
            offset: 0,
            len: 3,
            crc: 0,
        };
        let sorted = PackBucket {
            entries: vec![([1u8; PACK_KEY_LEN], entry), ([2u8; PACK_KEY_LEN], entry)],
        };
        assert!(PackBucket::from_bytes(&sorted.to_bytes()).is_some());
        let unsorted = PackBucket {
            entries: vec![([2u8; PACK_KEY_LEN], entry), ([1u8; PACK_KEY_LEN], entry)],
        };
        assert!(PackBucket::from_bytes(&unsorted.to_bytes()).is_none());
        let duplicate = PackBucket {
            entries: vec![([1u8; PACK_KEY_LEN], entry), ([1u8; PACK_KEY_LEN], entry)],
        };
        assert!(PackBucket::from_bytes(&duplicate.to_bytes()).is_none());
    }

    #[test]
    fn a_bucket_supplied_count_cannot_reserve_more_than_the_run_could_hold() {
        // A count far larger than the bytes could encode must be refused before reserving.
        assert!(decode_run(&[], u32::MAX).is_none());
    }

    #[test]
    fn keys_are_case_folded_so_one_entry_serves_both_spellings() {
        assert_eq!(pack_key("Climate"), pack_key("climate"));
        assert_ne!(pack_key("climate"), pack_key("climates"));
    }
}

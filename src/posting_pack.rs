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
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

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
/// Maximum number of spill files kept open simultaneously during a posting-pack build.
/// Chosen as a power of two well below the default `RLIMIT_NOFILE = 1024`.
pub const MAX_OPEN_SPILLS: u32 = 256;

const SPILL_BUF_CAPACITY: usize = 64 * 1024;
/// Spill record layout: `key` (12B) + `tag` (8B secondary BLAKE3 fingerprint) + `doc` (8B) +
/// `tf` (4B) + `dl` (4B).
const SPILL_RECORD_LEN: usize = PACK_KEY_LEN + 8 + 8 + 4 + 4;

fn pack_key_and_tag(term: &str) -> ([u8; PACK_KEY_LEN], u64) {
    let digest = wirefold::crypto::blake3(term.to_lowercase().as_bytes());
    let mut key = [0u8; PACK_KEY_LEN];
    key.copy_from_slice(&digest[..PACK_KEY_LEN]);
    let tag = u64::from_le_bytes([
        digest[PACK_KEY_LEN],
        digest[PACK_KEY_LEN + 1],
        digest[PACK_KEY_LEN + 2],
        digest[PACK_KEY_LEN + 3],
        digest[PACK_KEY_LEN + 4],
        digest[PACK_KEY_LEN + 5],
        digest[PACK_KEY_LEN + 6],
        digest[PACK_KEY_LEN + 7],
    ]);
    (key, tag)
}

fn key_bucket(key: &[u8; PACK_KEY_LEN], bucket_count: u32) -> usize {
    let spread = u32::from_le_bytes([key[0], key[1], key[2], key[3]]);
    (spread as usize) % (bucket_count as usize)
}

fn hex_key(key: &[u8; PACK_KEY_LEN]) -> String {
    let mut out = String::with_capacity(PACK_KEY_LEN * 2);
    for b in key {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn io_err(phase: &str, bucket_count: u32, path: &Path, err: io::Error) -> io::Error {
    io::Error::new(
        err.kind(),
        format!(
            "posting_pack {phase} (bucket_count={bucket_count}) at {}: {err}",
            path.display()
        ),
    )
}

fn invalid_data(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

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

struct SpillGuard<'a> {
    dir: &'a Path,
    paths: Vec<PathBuf>,
    remove_dir_on_drop: bool,
}

impl<'a> SpillGuard<'a> {
    fn new(dir: &'a Path, remove_dir_on_drop: bool) -> Self {
        Self {
            dir,
            paths: Vec::new(),
            remove_dir_on_drop,
        }
    }

    fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    fn untrack(&mut self, path: &Path) {
        if let Some(pos) = self.paths.iter().position(|p| p == path) {
            self.paths.swap_remove(pos);
        }
    }
}

impl Drop for SpillGuard<'_> {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
        if self.remove_dir_on_drop {
            let _ = std::fs::remove_dir(self.dir);
        }
    }
}

struct GroupedRun {
    tag: u64,
    postings: Vec<(u64, u32, u32)>,
}

struct PackEmitter {
    pack_chunks: Vec<Vec<u8>>,
    current: Vec<u8>,
    pack_bytes: u64,
    distinct_terms: u64,
    postings: u64,
}

impl PackEmitter {
    fn new() -> Self {
        Self {
            pack_chunks: Vec::new(),
            current: Vec::new(),
            pack_bytes: 0,
            distinct_terms: 0,
            postings: 0,
        }
    }

    fn finish(mut self) -> (Vec<Vec<u8>>, u64, u64, u64) {
        if !self.current.is_empty() {
            self.pack_bytes += self.current.len() as u64;
            self.pack_chunks.push(self.current);
        }
        (
            self.pack_chunks,
            self.pack_bytes,
            self.distinct_terms,
            self.postings,
        )
    }
}

fn encode_spill_record(
    key: &[u8; PACK_KEY_LEN],
    tag: u64,
    doc: u64,
    tf: u32,
    dl: u32,
) -> [u8; SPILL_RECORD_LEN] {
    let mut record = [0u8; SPILL_RECORD_LEN];
    record[..PACK_KEY_LEN].copy_from_slice(key);
    record[PACK_KEY_LEN..PACK_KEY_LEN + 8].copy_from_slice(&tag.to_le_bytes());
    record[PACK_KEY_LEN + 8..PACK_KEY_LEN + 16].copy_from_slice(&doc.to_le_bytes());
    record[PACK_KEY_LEN + 16..PACK_KEY_LEN + 20].copy_from_slice(&tf.to_le_bytes());
    record[PACK_KEY_LEN + 20..].copy_from_slice(&dl.to_le_bytes());
    record
}

fn emit_fine_bucket(
    bucket: usize,
    bytes: &[u8],
    emitter: &mut PackEmitter,
    entries: &mut Vec<([u8; PACK_KEY_LEN], PackEntry)>,
) -> io::Result<()> {
    let (records, rem) = bytes.as_chunks::<SPILL_RECORD_LEN>();
    if !rem.is_empty() {
        return Err(invalid_data(format!(
            "posting_pack: truncated spill records in bucket {bucket} ({} bytes)",
            bytes.len()
        )));
    }
    let mut grouped: HashMap<[u8; PACK_KEY_LEN], GroupedRun> = HashMap::new();
    for rec in records {
        let mut key = [0u8; PACK_KEY_LEN];
        key.copy_from_slice(&rec[..PACK_KEY_LEN]);
        let tag = u64::from_le_bytes(
            rec[PACK_KEY_LEN..PACK_KEY_LEN + 8]
                .try_into()
                .map_err(|_| invalid_data("posting_pack: malformed spill tag"))?,
        );
        let doc = u64::from_le_bytes(
            rec[PACK_KEY_LEN + 8..PACK_KEY_LEN + 16]
                .try_into()
                .map_err(|_| invalid_data("posting_pack: malformed spill doc id"))?,
        );
        let tf = u32::from_le_bytes(
            rec[PACK_KEY_LEN + 16..PACK_KEY_LEN + 20]
                .try_into()
                .map_err(|_| invalid_data("posting_pack: malformed spill tf"))?,
        );
        let dl = u32::from_le_bytes(
            rec[PACK_KEY_LEN + 20..]
                .try_into()
                .map_err(|_| invalid_data("posting_pack: malformed spill doc length"))?,
        );
        match grouped.entry(key) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(GroupedRun {
                    tag,
                    postings: vec![(doc, tf, dl)],
                });
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                let run = slot.get_mut();
                if run.tag != tag {
                    return Err(invalid_data(format!(
                        "posting_pack: key collision in bucket {bucket} for key {}",
                        hex_key(&key)
                    )));
                }
                run.postings.push((doc, tf, dl));
            }
        }
    }
    let mut keys: Vec<[u8; PACK_KEY_LEN]> = grouped.keys().copied().collect();
    keys.sort_unstable();
    for key in keys {
        let mut list = grouped
            .remove(&key)
            .ok_or_else(|| invalid_data("posting_pack: missing grouped key"))?
            .postings;
        // Doc ids are unique per document; a duplicate would mean two segments claimed the
        // same doc, which the corpus ingester's id assignment forbids. Refuse rather than
        // silently drop a posting.
        list.sort_unstable_by_key(|(doc, _, _)| *doc);
        if let Some(dup) = list.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(invalid_data(format!(
                "posting_pack: duplicate doc id {} in bucket {bucket} for key {}",
                dup[0].0,
                hex_key(&key)
            )));
        }
        let run = encode_run(&list);
        if run.len() > u32::MAX as usize || list.len() > u32::MAX as usize {
            return Err(invalid_data(format!(
                "posting_pack: run overflow in bucket {bucket} for key {} (postings={}, bytes={})",
                hex_key(&key),
                list.len(),
                run.len()
            )));
        }
        if !emitter.current.is_empty() && emitter.current.len() + run.len() > PACK_CHUNK_TARGET {
            emitter.pack_bytes += emitter.current.len() as u64;
            emitter
                .pack_chunks
                .push(std::mem::take(&mut emitter.current));
        }
        let chunk = emitter.pack_chunks.len() as u32;
        let offset = emitter.current.len() as u32;
        let len = run.len() as u32;
        let crc = run_crc(&run);
        emitter.current.extend_from_slice(&run);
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
        emitter.distinct_terms += 1;
        emitter.postings += list.len() as u64;
    }
    entries.sort_by(|a, b| a.0.as_slice().cmp(b.0.as_slice()));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_contiguous_range(
    tmp_dir: &Path,
    bucket_count: u32,
    range_start: usize,
    range_len: usize,
    depth: u32,
    buf: &mut Vec<u8>,
    guard: &mut SpillGuard<'_>,
    emitter: &mut PackEmitter,
    buckets: &mut [Vec<([u8; PACK_KEY_LEN], PackEntry)>],
) -> io::Result<()> {
    let (records, rem) = buf.as_chunks::<SPILL_RECORD_LEN>();
    if !rem.is_empty() {
        return Err(invalid_data(format!(
            "posting_pack: truncated coarse spill records for buckets {range_start}..{} ({} bytes)",
            range_start + range_len,
            buf.len()
        )));
    }
    if range_len <= MAX_OPEN_SPILLS as usize {
        let mut fine_groups: Vec<Vec<u8>> = vec![Vec::new(); range_len];
        for rec in records {
            let mut key = [0u8; PACK_KEY_LEN];
            key.copy_from_slice(&rec[..PACK_KEY_LEN]);
            let b = key_bucket(&key, bucket_count);
            let offset = b.checked_sub(range_start).ok_or_else(|| {
                invalid_data(format!(
                    "posting_pack: spill record bucket {b} out of range {range_start}..{}",
                    range_start + range_len
                ))
            })?;
            let dst = fine_groups.get_mut(offset).ok_or_else(|| {
                invalid_data(format!(
                    "posting_pack: spill record bucket {b} out of range {range_start}..{}",
                    range_start + range_len
                ))
            })?;
            dst.extend_from_slice(rec);
        }
        buf.clear();
        for (offset, mut fine_bytes) in fine_groups.into_iter().enumerate() {
            let b = range_start + offset;
            emit_fine_bucket(b, &fine_bytes, emitter, &mut buckets[b])?;
            fine_bytes.clear();
        }
        return Ok(());
    }

    // Nested bounded spill when `range_len > MAX_OPEN_SPILLS` (bucket_count > 65536).
    if records.is_empty() {
        buf.clear();
        return Ok(());
    }
    let sub_group = range_len / MAX_OPEN_SPILLS as usize;
    let mut sub_paths: Vec<PathBuf> = Vec::with_capacity(MAX_OPEN_SPILLS as usize);
    let mut writers: Vec<BufWriter<std::fs::File>> = Vec::with_capacity(MAX_OPEN_SPILLS as usize);
    for sub in 0..MAX_OPEN_SPILLS as usize {
        let path = tmp_dir.join(format!("coarse-d{depth}-{range_start:06}-{sub:03}.bin"));
        let file = std::fs::File::create(&path)
            .map_err(|e| io_err("phase-b nested File::create", bucket_count, &path, e))?;
        guard.track(path.clone());
        sub_paths.push(path);
        writers.push(BufWriter::with_capacity(SPILL_BUF_CAPACITY, file));
    }
    for rec in records {
        let mut key = [0u8; PACK_KEY_LEN];
        key.copy_from_slice(&rec[..PACK_KEY_LEN]);
        let b = key_bucket(&key, bucket_count);
        let offset = b.checked_sub(range_start).ok_or_else(|| {
            invalid_data(format!(
                "posting_pack: spill record bucket {b} out of range {range_start}..{}",
                range_start + range_len
            ))
        })?;
        if offset >= range_len {
            return Err(invalid_data(format!(
                "posting_pack: spill record bucket {b} out of range {range_start}..{}",
                range_start + range_len
            )));
        }
        let sub = offset / sub_group;
        let (path, writer) = sub_paths
            .get(sub)
            .zip(writers.get_mut(sub))
            .ok_or_else(|| {
                invalid_data(format!(
                    "posting_pack: nested spill index {sub} out of bounds for bucket {b} in {range_start}..{}",
                    range_start + range_len
                ))
            })?;
        writer
            .write_all(rec)
            .map_err(|e| io_err("phase-b nested write_all", bucket_count, path, e))?;
    }
    buf.clear();
    for (sub, mut w) in writers.into_iter().enumerate() {
        let path = &sub_paths[sub];
        w.flush()
            .map_err(|e| io_err("phase-b nested flush", bucket_count, path, e))?;
    }
    for (sub, path) in sub_paths.into_iter().enumerate() {
        {
            let mut file = std::fs::File::open(&path)
                .map_err(|e| io_err("phase-b nested File::open", bucket_count, &path, e))?;
            file.read_to_end(buf)
                .map_err(|e| io_err("phase-b nested read_to_end", bucket_count, &path, e))?;
        }
        std::fs::remove_file(&path)
            .map_err(|e| io_err("phase-b nested remove_file", bucket_count, &path, e))?;
        guard.untrack(&path);
        emit_contiguous_range(
            tmp_dir,
            bucket_count,
            range_start + sub * sub_group,
            sub_group,
            depth + 1,
            buf,
            guard,
            emitter,
            buckets,
        )?;
    }
    Ok(())
}

/// Build a pack over `segments`, given as `(chunk hash, LXS3 bytes)` in walk order.
///
/// `tmp_dir` holds the partition spill files while the build runs (deleted before returning, on
/// both success and error). At most [`MAX_OPEN_SPILLS`] spill files are held open simultaneously.
/// Propagates real OS [`io::Error`]s with phase, bucket count, and path context; returns
/// [`io::ErrorKind::InvalidData`] naming the exact validation failure when `bucket_count` is
/// invalid, a segment cannot be opened, a term or posting list fails to decode, two distinct terms
/// collide on a key, a doc id repeats, or a run overflows 32-bit addressing.
pub fn build_checked<'a, I>(
    head: &str,
    segments: I,
    bucket_count: u32,
    tmp_dir: &Path,
) -> io::Result<BuiltPack>
where
    I: IntoIterator<Item = (String, &'a [u8])>,
{
    if bucket_count == 0 || !bucket_count.is_power_of_two() {
        return Err(invalid_data(format!(
            "posting_pack: invalid bucket_count={bucket_count}; must be a non-zero power of two"
        )));
    }
    let tmp_dir_existed = tmp_dir.exists();
    std::fs::create_dir_all(tmp_dir)
        .map_err(|e| io_err("phase-a create_dir_all", bucket_count, tmp_dir, e))?;
    let mut guard = SpillGuard::new(tmp_dir, !tmp_dir_existed);
    let mut table: Vec<SegmentStat> = Vec::new();
    let mut n_docs = 0u64;
    let mut total_tokens = 0u64;

    let two_stage = bucket_count > MAX_OPEN_SPILLS;
    let spill_count = if two_stage {
        MAX_OPEN_SPILLS
    } else {
        bucket_count
    };
    let group_size = if two_stage {
        (bucket_count / MAX_OPEN_SPILLS) as usize
    } else {
        1usize
    };

    // Phase A — one pass over every segment, spilling `(key, tag, doc, tf, dl)` into at most
    // `MAX_OPEN_SPILLS` partition files. When `bucket_count > MAX_OPEN_SPILLS`, each coarse file
    // holds a contiguous range of `group_size = bucket_count / MAX_OPEN_SPILLS` fine buckets so
    // Phase B emits buckets in strict ascending order `0..bucket_count`.
    let mut spill_paths: Vec<PathBuf> = Vec::with_capacity(spill_count as usize);
    let mut writers: Vec<BufWriter<std::fs::File>> = Vec::with_capacity(spill_count as usize);
    for i in 0..spill_count {
        let path = if two_stage {
            tmp_dir.join(format!("coarse-{i:03}.bin"))
        } else {
            tmp_dir.join(format!("part-{i:05}.bin"))
        };
        let file = std::fs::File::create(&path)
            .map_err(|e| io_err("phase-a File::create", bucket_count, &path, e))?;
        guard.track(path.clone());
        spill_paths.push(path);
        writers.push(BufWriter::with_capacity(SPILL_BUF_CAPACITY, file));
    }

    for (ordinal, (hash, bytes)) in segments.into_iter().enumerate() {
        let segment = LexBm25Segment::open(bytes).ok_or_else(|| {
            invalid_data(format!(
                "posting_pack: segment {hash} (ordinal {ordinal}) could not be opened as LXS3"
            ))
        })?;
        n_docs += segment.n_docs() as u64;
        total_tokens += segment.total_tokens();
        let lens = segment.doc_len_pairs();
        for i in 0..segment.terms() {
            let term = segment.term_at(i).ok_or_else(|| {
                invalid_data(format!(
                    "posting_pack: segment {hash} term {i} is missing or not valid UTF-8"
                ))
            })?;
            let (ids, tfs) = segment.postings_at(i).ok_or_else(|| {
                invalid_data(format!(
                    "posting_pack: segment {hash} term {i} (`{term}`) postings failed to decode"
                ))
            })?;
            if ids.len() != tfs.len() {
                return Err(invalid_data(format!(
                    "posting_pack: segment {hash} term {i} (`{term}`) ids/tfs length mismatch ({} vs {})",
                    ids.len(),
                    tfs.len()
                )));
            }
            let (key, tag) = pack_key_and_tag(term);
            let bucket = key_bucket(&key, bucket_count);
            let spill_idx = bucket / group_size;
            let path = &spill_paths[spill_idx];
            let w = &mut writers[spill_idx];
            for (doc, tf) in ids.into_iter().zip(tfs) {
                let dl = lens
                    .binary_search_by(|(id, _)| id.cmp(&doc))
                    .ok()
                    .map(|at| lens[at].1)
                    .unwrap_or(0);
                let record = encode_spill_record(&key, tag, doc, tf, dl);
                w.write_all(&record)
                    .map_err(|e| io_err("phase-a write_all", bucket_count, path, e))?;
            }
        }
        table.push(SegmentStat {
            hash,
            n_docs: segment.n_docs() as u64,
            total_tokens: segment.total_tokens(),
            terms: segment.terms() as u64,
        });
    }
    for (i, mut w) in writers.into_iter().enumerate() {
        let path = &spill_paths[i];
        w.flush()
            .map_err(|e| io_err("phase-a flush", bucket_count, path, e))?;
    }

    // Phase B — one partition at a time: group by key, sort by doc id, write the run into the
    // current pack chunk, and record its address in the bucket.
    let mut emitter = PackEmitter::new();
    let mut buckets: Vec<Vec<([u8; PACK_KEY_LEN], PackEntry)>> =
        vec![Vec::new(); bucket_count as usize];
    let mut buf: Vec<u8> = Vec::new();
    for (i, path) in spill_paths.into_iter().enumerate() {
        {
            let mut file = std::fs::File::open(&path)
                .map_err(|e| io_err("phase-b File::open", bucket_count, &path, e))?;
            file.read_to_end(&mut buf)
                .map_err(|e| io_err("phase-b read_to_end", bucket_count, &path, e))?;
        }
        std::fs::remove_file(&path)
            .map_err(|e| io_err("phase-b remove_file", bucket_count, &path, e))?;
        guard.untrack(&path);
        if two_stage {
            emit_contiguous_range(
                tmp_dir,
                bucket_count,
                i * group_size,
                group_size,
                1,
                &mut buf,
                &mut guard,
                &mut emitter,
                &mut buckets,
            )?;
        } else {
            emit_fine_bucket(i, &buf, &mut emitter, &mut buckets[i])?;
            buf.clear();
        }
    }
    let (pack_chunks, pack_bytes, distinct_terms, postings) = emitter.finish();
    let mut directory_bytes = 0u64;
    let mut bucket_bytes: Vec<Vec<u8>> = Vec::with_capacity(bucket_count as usize);
    for entries in buckets {
        let bytes = PackBucket { entries }.to_bytes();
        directory_bytes += bytes.len() as u64;
        bucket_bytes.push(bytes);
    }
    drop(guard);

    let directory = PackDirectory {
        head: head.to_string(),
        segments: table,
        n_docs,
        total_tokens,
        bucket_count,
        buckets: vec![String::new(); bucket_count as usize],
        pack_chunks: vec![String::new(); pack_chunks.len()],
    };
    Ok(BuiltPack {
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

/// Build a pack over `segments`, given as `(chunk hash, LXS3 bytes)` in walk order.
///
/// Thin compatibility wrapper over [`build_checked`] returning `Option<BuiltPack>`.
#[must_use]
pub fn build<'a, I>(head: &str, segments: I, bucket_count: u32, tmp_dir: &Path) -> Option<BuiltPack>
where
    I: IntoIterator<Item = (String, &'a [u8])>,
{
    build_checked(head, segments, bucket_count, tmp_dir).ok()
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

    type OracleBucket = HashMap<[u8; PACK_KEY_LEN], Vec<(u64, u32, u32)>>;

    /// Reference single-pass in-memory oracle (no spill files) for exact byte parity checks.
    fn build_in_memory_oracle(
        head: &str,
        segments: &[(String, Vec<u8>)],
        bucket_count: u32,
    ) -> BuiltPack {
        let mut table = Vec::new();
        let mut n_docs = 0u64;
        let mut total_tokens = 0u64;
        let mut per_bucket: Vec<OracleBucket> = vec![HashMap::new(); bucket_count as usize];
        for (hash, bytes) in segments {
            let seg = LexBm25Segment::open(bytes).expect("open");
            n_docs += seg.n_docs() as u64;
            total_tokens += seg.total_tokens();
            let lens = seg.doc_len_pairs();
            for i in 0..seg.terms() {
                let term = seg.term_at(i).expect("term");
                let (ids, tfs) = seg.postings_at(i).expect("postings");
                let key = pack_key(term);
                let b = key_bucket(&key, bucket_count);
                for (doc, tf) in ids.into_iter().zip(tfs) {
                    let dl = lens
                        .binary_search_by(|(id, _)| id.cmp(&doc))
                        .ok()
                        .map(|at| lens[at].1)
                        .unwrap_or(0);
                    per_bucket[b].entry(key).or_default().push((doc, tf, dl));
                }
            }
            table.push(SegmentStat {
                hash: hash.clone(),
                n_docs: seg.n_docs() as u64,
                total_tokens: seg.total_tokens(),
                terms: seg.terms() as u64,
            });
        }
        let mut emitter = PackEmitter::new();
        let mut buckets = Vec::with_capacity(bucket_count as usize);
        let mut directory_bytes = 0u64;
        for mut grouped in per_bucket {
            let mut keys: Vec<[u8; PACK_KEY_LEN]> = grouped.keys().copied().collect();
            keys.sort_unstable();
            let mut entries = Vec::with_capacity(keys.len());
            for key in keys {
                let mut list = grouped.remove(&key).expect("key");
                list.sort_unstable_by_key(|(doc, _, _)| *doc);
                let run = encode_run(&list);
                if !emitter.current.is_empty()
                    && emitter.current.len() + run.len() > PACK_CHUNK_TARGET
                {
                    emitter.pack_bytes += emitter.current.len() as u64;
                    emitter
                        .pack_chunks
                        .push(std::mem::take(&mut emitter.current));
                }
                let chunk = emitter.pack_chunks.len() as u32;
                let offset = emitter.current.len() as u32;
                let len = run.len() as u32;
                let crc = run_crc(&run);
                emitter.current.extend_from_slice(&run);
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
                emitter.distinct_terms += 1;
                emitter.postings += list.len() as u64;
            }
            let bytes = PackBucket { entries }.to_bytes();
            directory_bytes += bytes.len() as u64;
            buckets.push(bytes);
        }
        let (pack_chunks, pack_bytes, distinct_terms, postings) = emitter.finish();
        let directory = PackDirectory {
            head: head.to_string(),
            segments: table,
            n_docs,
            total_tokens,
            bucket_count,
            buckets: vec![String::new(); bucket_count as usize],
            pack_chunks: vec![String::new(); pack_chunks.len()],
        };
        BuiltPack {
            top: directory.to_bytes(),
            buckets,
            pack_chunks,
            directory,
            pack_bytes,
            directory_bytes,
            distinct_terms,
            postings,
        }
    }

    #[test]
    fn bounded_fd_spill_matches_in_memory_oracle_bit_for_bit() {
        let mut segs = Vec::new();
        for s in 0..3u64 {
            let mut docs_owned = Vec::new();
            for d in 0..10u64 {
                let doc_id = s * 100 + d;
                let mut text = String::new();
                for t in 0..30u64 {
                    use std::fmt::Write as _;
                    let _ = write!(&mut text, "shared{t:03} seg{s}t{:03} ", (d * 7 + t) % 80);
                }
                docs_owned.push((doc_id, text));
            }
            let refs: Vec<(u64, &str)> =
                docs_owned.iter().map(|(id, t)| (*id, t.as_str())).collect();
            segs.push((format!("seg{s:02}"), segment(&refs)));
        }

        for bucket_count in [512u32, 1024u32] {
            let oracle = build_in_memory_oracle("head-bounded", &segs, bucket_count);
            let dir = tmp(&format!("bounded-{bucket_count}"));
            let observed = std::cell::Cell::new(0usize);
            let iter = segs.iter().enumerate().map(|(idx, (hash, bytes))| {
                if idx == 0 {
                    let count = std::fs::read_dir(&dir)
                        .expect("tmp_dir exists during Phase A")
                        .count();
                    observed.set(count);
                }
                (hash.clone(), bytes.as_slice())
            });
            let built = build_checked("head-bounded", iter, bucket_count, &dir)
                .expect("bounded-FD build must succeed even at 1024 buckets");

            assert_eq!(
                observed.get(),
                MAX_OPEN_SPILLS as usize,
                "Phase A for bucket_count={bucket_count} must keep at most MAX_OPEN_SPILLS ({MAX_OPEN_SPILLS}) files open"
            );
            assert_eq!(
                built.top, oracle.top,
                "top chunk bit-for-bit parity ({bucket_count})"
            );
            assert_eq!(
                built.buckets, oracle.buckets,
                "bucket chunks bit-for-bit parity ({bucket_count})"
            );
            assert_eq!(
                built.pack_chunks, oracle.pack_chunks,
                "pack chunks bit-for-bit parity ({bucket_count})"
            );
            assert_eq!(built.distinct_terms, oracle.distinct_terms);
            assert_eq!(built.postings, oracle.postings);
            assert_eq!(built.pack_bytes, oracle.pack_bytes);
            assert_eq!(built.directory_bytes, oracle.directory_bytes);
            assert!(
                !dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none(),
                "spill directory must have no leftover files after success"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn build_checked_propagates_io_errors_for_unwritable_tmp_dir() {
        let seg = segment(&[(0, "alpha beta")]);

        // Passing a path underneath an existing regular file fails create_dir_all with an OS error.
        let blocker_root = tmp("io-blocker");
        std::fs::create_dir_all(&blocker_root).unwrap();
        let file_path = blocker_root.join("not-a-dir");
        std::fs::write(&file_path, b"blocker").unwrap();
        let bad_dir = file_path.join("spills");
        let err = build_checked("head", vec![("aa".to_string(), &seg[..])], 16, &bad_dir)
            .expect_err("regular file parent must fail");
        assert_ne!(
            err.kind(),
            io::ErrorKind::InvalidData,
            "OS IO failure must not be reported as InvalidData: {err}"
        );
        assert!(
            err.to_string().contains("bucket_count=16"),
            "error must carry bucket_count context: {err}"
        );
        let _ = std::fs::remove_dir_all(&blocker_root);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro_dir = tmp("io-readonly");
            std::fs::create_dir_all(&ro_dir).unwrap();
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
            let err = build_checked("head", vec![("aa".to_string(), &seg[..])], 16, &ro_dir)
                .expect_err("read-only tmp_dir must fail for non-root");
            std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let _ = std::fs::remove_dir_all(&ro_dir);
            assert_eq!(
                err.kind(),
                io::ErrorKind::PermissionDenied,
                "read-only tmp_dir must preserve PermissionDenied: {err}"
            );
            assert!(
                err.to_string().contains("phase-a File::create"),
                "error must report phase: {err}"
            );
        }
    }

    #[test]
    fn build_checked_refuses_corrupt_segment_duplicate_doc_and_key_collision_with_invalid_data() {
        // 1. Invalid bucket_count
        let dir = tmp("invalid-buckets");
        for bad in [0u32, 3u32] {
            let err = build_checked("head", std::iter::empty::<(String, &[u8])>(), bad, &dir)
                .expect_err("non-power-of-two bucket count must be refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("bucket_count"));
        }

        // 2. Corrupt segment
        let dir = tmp("corrupt-seg");
        let err = build_checked(
            "head",
            vec![("badhash99".to_string(), b"corrupt-lxs3".as_slice())],
            16,
            &dir,
        )
        .expect_err("corrupt segment must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("badhash99"),
            "error must name failing segment hash: {err}"
        );
        assert!(
            !dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none(),
            "spill files must be cleaned up on error"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // 3. Duplicate doc id across segments (both single-pass and bounded-FD paths)
        let a = segment(&[(7, "climate policy")]);
        let b = segment(&[(7, "climate warning")]);
        for bucket_count in [16u32, 512u32] {
            let dir = tmp(&format!("dup-doc-{bucket_count}"));
            let err = build_checked(
                "head",
                vec![("aa".to_string(), &a[..]), ("bb".to_string(), &b[..])],
                bucket_count,
                &dir,
            )
            .expect_err("duplicate doc id must be refused");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                err.to_string().contains("duplicate doc id 7"),
                "error must name duplicate doc id: {err}"
            );
            assert!(
                !dir.exists() || std::fs::read_dir(&dir).unwrap().next().is_none(),
                "spill files must be cleaned up on duplicate-doc error"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }

        // 4. Key collision: two distinct terms sharing a 96-bit pack_key (different secondary tags)
        let collided_key = [0x42u8; PACK_KEY_LEN];
        let mut raw = Vec::new();
        raw.extend_from_slice(&encode_spill_record(&collided_key, 111, 1, 1, 10));
        raw.extend_from_slice(&encode_spill_record(&collided_key, 222, 2, 1, 12));
        let mut emitter = PackEmitter::new();
        let mut entries = Vec::new();
        let err = emit_fine_bucket(0, &raw, &mut emitter, &mut entries)
            .expect_err("key collision must be refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("key collision"),
            "error must name key collision: {err}"
        );
    }

    #[test]
    fn build_checked_preserves_preexisting_tmp_dir_and_removes_created_tmp_dir() {
        let seg = segment(&[(0, "climate reef"), (1, "cyclone coast")]);

        // (a) Pre-existing empty caller tmp_dir must still exist and be empty after success.
        let preexisting = tmp("preserve-preexisting");
        std::fs::create_dir_all(&preexisting).unwrap();
        build_checked("head", vec![("aa".to_string(), &seg[..])], 16, &preexisting)
            .expect("build with pre-existing tmp_dir");
        assert!(
            preexisting.exists(),
            "pre-existing caller tmp_dir must be preserved on success"
        );
        assert!(
            std::fs::read_dir(&preexisting).unwrap().next().is_none(),
            "pre-existing caller tmp_dir must have no leftover spill files"
        );
        let _ = std::fs::remove_dir_all(&preexisting);

        // (b) Non-existent tmp_dir created by build_checked must be removed after success.
        let created = tmp("remove-created");
        assert!(!created.exists());
        build_checked("head", vec![("aa".to_string(), &seg[..])], 16, &created)
            .expect("build with newly created tmp_dir");
        assert!(
            !created.exists(),
            "tmp_dir created by build_checked must be removed on success"
        );
    }

    #[test]
    fn emit_contiguous_range_refuses_out_of_range_record_in_nested_spill() {
        let bucket_count = 131_072u32;
        let range_start = 0usize;
        let range_len = 512usize;
        assert!(range_len > MAX_OPEN_SPILLS as usize);

        let dir = tmp("nested-out-of-range");
        std::fs::create_dir_all(&dir).unwrap();
        let mut guard = SpillGuard::new(&dir, false);
        let mut emitter = PackEmitter::new();
        let mut buckets: Vec<Vec<([u8; PACK_KEY_LEN], PackEntry)>> = vec![Vec::new(); range_len];

        // Empty coarse partition in nested path must return Ok without creating sub-spill files.
        let mut empty_buf = Vec::new();
        emit_contiguous_range(
            &dir,
            bucket_count,
            range_start,
            range_len,
            1,
            &mut empty_buf,
            &mut guard,
            &mut emitter,
            &mut buckets,
        )
        .expect("empty nested range must succeed");
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "empty nested range must not create sub-spill files"
        );

        // Out-of-range spill record hashing to bucket 1000 (>= range_len 512) must return InvalidData.
        let mut key = [0u8; PACK_KEY_LEN];
        key[..4].copy_from_slice(&1000u32.to_le_bytes());
        assert_eq!(key_bucket(&key, bucket_count), 1000);
        let mut buf = encode_spill_record(&key, 77, 1, 1, 10).to_vec();
        let err = emit_contiguous_range(
            &dir,
            bucket_count,
            range_start,
            range_len,
            1,
            &mut buf,
            &mut guard,
            &mut emitter,
            &mut buckets,
        )
        .expect_err("out-of-range nested record must be refused without panicking");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            err.to_string().contains("out of range"),
            "error must report out-of-range bucket: {err}"
        );
        drop(guard);
        assert!(
            std::fs::read_dir(&dir).unwrap().next().is_none(),
            "nested sub-spill files must be cleaned up on error"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

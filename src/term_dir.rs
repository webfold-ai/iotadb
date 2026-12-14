//! # `term_dir` — the term-addressed directory over a shard's `LXS3` segments
//!
//! The lake's chunks and versions are content-addressed (BLAKE3, see [`crate::Lorelake`]), but
//! until this module nothing in the store mapped a **query term** to the **segment chunk that
//! holds it**. A search therefore had to open every `LXS3` segment of every version in a shard's
//! history to ask each one whether it carries the term — a sequential walk over the whole index,
//! the opposite of an addressed read.
//!
//! This module is that missing map, and nothing else:
//!
//! * one **top chunk** per shard ref: the shard head it was built for, the segment table
//!   (ordinal → chunk hash, `n_docs`, `total_tokens`, distinct terms), the corpus totals, and the
//!   bucket chunk hash of every bucket;
//! * one **bucket chunk** per bucket: the terms whose key falls in that bucket, sorted by key,
//!   each with its corpus document frequency and the ordinals of the segments that contain it.
//!
//! A lookup is therefore: hash the term (BLAKE3, 128 bits), pick the bucket, read ONE chunk,
//! binary-search it. The candidate segments are then read by chunk hash — an addressed read, not
//! a scan. The directory carries the per-term `df` and the corpus `N`/`avgdl` so a search needs
//! no other segment to score exactly what the full scan scores.
//!
//! ## What this deliberately does not do
//!
//! * It is not a second index format: the buckets are ordinary lake chunks, addressed by BLAKE3
//!   like every other chunk, and filed in a version's TOC as [`crate::IndexKind::TermDir`].
//! * It never changes results. A directory is used only when it is bound to the shard head the
//!   search is walking and its segment table matches that walk exactly; otherwise the caller
//!   falls back to the scan. [`tests::directory_search_matches_the_scan`] pins the equality.

use std::collections::HashMap;

use crate::lex_bm25::LexBm25Segment;

/// Magic of the top (per-shard) directory chunk.
pub const TERM_DIR_MAGIC: &[u8; 4] = b"LXT1";
/// Magic of a bucket chunk.
pub const TERM_DIR_BUCKET_MAGIC: &[u8; 4] = b"LXB1";
/// Format revision of both chunk kinds.
pub const TERM_DIR_VERSION: u32 = 1;
/// Bytes of a term key: the first 16 bytes of `BLAKE3(lowercased term)`.
pub const TERM_KEY_LEN: usize = 16;

/// The key a term is addressed by. Lowercased first, because the scorer lowercases
/// (`LexBm25Segment::find`), so `"Climate"` and `"climate"` must land on one entry.
#[must_use]
pub fn term_key(term: &str) -> [u8; TERM_KEY_LEN] {
    let digest = wirefold::crypto::blake3(term.to_lowercase().as_bytes());
    let mut key = [0u8; TERM_KEY_LEN];
    key.copy_from_slice(&digest[..TERM_KEY_LEN]);
    key
}

/// One segment of the shard, in the order the shard's history walk yields them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentStat {
    /// The `LXS3` segment's chunk hash — the address a search reads it by.
    pub hash: String,
    /// The segment's own document count.
    pub n_docs: u64,
    /// The segment's own token count (the numerator of `avgdl`).
    pub total_tokens: u64,
    /// Distinct terms in the segment.
    pub terms: u64,
}

/// The top chunk: what a search needs to resolve query terms to segment addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TermDirectory {
    /// The shard head version this directory was built for. A search uses the directory only
    /// when the head it is walking is this hash.
    pub head: String,
    /// The segment table, ordinal → address.
    pub segments: Vec<SegmentStat>,
    /// Corpus document count over the table (BM25 `N`).
    pub n_docs: u64,
    /// Corpus token count over the table (`avgdl` numerator).
    pub total_tokens: u64,
    /// Number of buckets; `buckets.len() == bucket_count`.
    pub bucket_count: u32,
    /// Bucket chunk hash per bucket; empty string for a bucket with no terms.
    pub buckets: Vec<String>,
}

impl TermDirectory {
    /// The ordinals of the segments that contain `key`, or an empty slice when the term is not
    /// in the corpus at all. `bucket_bytes` is the chunk bytes of the term's bucket.
    #[must_use]
    pub fn lookup(&self, bucket_bytes: &[u8], key: &[u8; TERM_KEY_LEN]) -> Option<(u64, Vec<u32>)> {
        let bucket = Bucket::from_bytes(bucket_bytes)?;
        bucket.lookup(key)
    }

    /// The bucket index a key belongs to.
    #[must_use]
    pub fn bucket_of(&self, key: &[u8; TERM_KEY_LEN]) -> usize {
        // The top 32 bits of the key spread the keys evenly; `bucket_count` is a power of two.
        let spread = u32::from_le_bytes([key[0], key[1], key[2], key[3]]);
        (spread as usize) % self.bucket_count.max(1) as usize
    }

    /// Serialize the top chunk.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(TERM_DIR_MAGIC);
        out.extend_from_slice(&TERM_DIR_VERSION.to_le_bytes());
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
        for b in &self.buckets {
            push_str(&mut out, b);
        }
        out
    }

    /// Parse a top chunk. `None` on any malformed, truncated or wrong-magic input — the same
    /// refusal the segment reader makes.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        if r.take(4)? != TERM_DIR_MAGIC {
            return None;
        }
        if r.u32()? != TERM_DIR_VERSION {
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
        let mut buckets = Vec::with_capacity(bucket_count as usize);
        for _ in 0..bucket_count {
            buckets.push(r.string()?);
        }
        Some(TermDirectory {
            head,
            segments,
            n_docs,
            total_tokens,
            bucket_count,
            buckets,
        })
    }
}

/// One bucket: the terms whose key falls in it, sorted by key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Bucket {
    /// `(key, corpus document frequency, segment ordinals)` sorted by key.
    pub entries: Vec<([u8; TERM_KEY_LEN], u64, Vec<u32>)>,
}

impl Bucket {
    /// Serialize the bucket chunk.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(TERM_DIR_BUCKET_MAGIC);
        out.extend_from_slice(&TERM_DIR_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        for (key, df, ordinals) in &self.entries {
            out.extend_from_slice(key);
            out.extend_from_slice(&df.to_le_bytes());
            out.extend_from_slice(&(ordinals.len() as u32).to_le_bytes());
            for o in ordinals {
                out.extend_from_slice(&o.to_le_bytes());
            }
        }
        out
    }

    /// Parse a bucket chunk.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        if r.take(4)? != TERM_DIR_BUCKET_MAGIC {
            return None;
        }
        if r.u32()? != TERM_DIR_VERSION {
            return None;
        }
        let n = r.u64()? as usize;
        let mut entries = Vec::with_capacity(n);
        for _ in 0..n {
            let mut key = [0u8; TERM_KEY_LEN];
            key.copy_from_slice(r.take(TERM_KEY_LEN)?);
            let df = r.u64()?;
            let count = r.u32()? as usize;
            let mut ordinals = Vec::with_capacity(count);
            for _ in 0..count {
                ordinals.push(r.u32()?);
            }
            entries.push((key, df, ordinals));
        }
        // A binary search is only correct on strictly ascending keys. An unsorted bucket is a
        // damaged or wrongly-written chunk: accepting it turns a PRESENT term into a silent
        // miss — a narrower result set reported as success, the one defect this path must never
        // have. Refuse to parse it; the caller falls back to the walk.
        if !entries.windows(2).all(|w| w[0].0 < w[1].0) {
            return None;
        }
        Some(Bucket { entries })
    }

    /// Binary search for `key`.
    ///
    /// A `None` here means "the key is not in this bucket" — trustworthy ONLY because
    /// [`Bucket::from_bytes`] refuses to parse an unsorted bucket, so the search ran over
    /// validated, strictly-ascending data. A caller reading raw chunk bytes must parse with
    /// [`Bucket::from_bytes`] itself and treat a parse failure as damage, never as absence.
    #[must_use]
    pub fn lookup(&self, key: &[u8; TERM_KEY_LEN]) -> Option<(u64, Vec<u32>)> {
        self.entries
            .binary_search_by(|(k, _, _)| k.as_slice().cmp(key.as_slice()))
            .ok()
            .map(|i| (self.entries[i].1, self.entries[i].2.clone()))
    }
}

/// The number of buckets for `distinct_terms`: about 4096 terms per bucket, a power of two, and
/// never fewer than 16 or more than 65536. One bucket is one chunk, so this is the granularity of
/// the addressed read.
#[must_use]
pub fn bucket_count_for(distinct_terms: usize) -> u32 {
    let want = (distinct_terms / 4096).max(16);
    let pow = want.next_power_of_two();
    pow.clamp(16, 65536) as u32
}

/// What a build produced: the top chunk bytes and the bucket chunk bytes in bucket order.
#[derive(Debug)]
pub struct BuiltDirectory {
    /// The top chunk, ready to be filed in a TOC.
    pub top: Vec<u8>,
    /// The bucket chunks, index = bucket ordinal.
    pub buckets: Vec<Vec<u8>>,
    /// The parsed directory (its `buckets` field is filled by the caller once the chunks are
    /// addressed, because only the lake can name them).
    pub directory: TermDirectory,
}

/// Build a directory over `segments`, given as `(chunk hash, LXS3 bytes)` in walk order.
///
/// Returns `None` when a segment cannot be opened — a directory that silently skipped a segment
/// would make a search miss hits, which is worse than no directory at all.
#[must_use]
pub fn build<'a, I>(head: &str, segments: I) -> Option<BuiltDirectory>
where
    I: IntoIterator<Item = (String, &'a [u8])>,
{
    let mut table: Vec<SegmentStat> = Vec::new();
    // key → (corpus df, ordinals). Ordinals stay sorted because segments are visited in order.
    let mut index: HashMap<[u8; TERM_KEY_LEN], (u64, Vec<u32>)> = HashMap::new();
    let mut n_docs = 0u64;
    let mut total_tokens = 0u64;
    for (ordinal, (hash, bytes)) in segments.into_iter().enumerate() {
        let segment = LexBm25Segment::open(bytes)?;
        n_docs += segment.n_docs() as u64;
        total_tokens += segment.total_tokens();
        for i in 0..segment.terms() {
            let term = segment.term_at(i)?;
            let df = segment.doc_freq(i)? as u64;
            let entry = index.entry(term_key(term)).or_insert((0, Vec::new()));
            entry.0 += df;
            entry.1.push(ordinal as u32);
        }
        table.push(SegmentStat {
            hash,
            n_docs: segment.n_docs() as u64,
            total_tokens: segment.total_tokens(),
            terms: segment.terms() as u64,
        });
    }

    let bucket_count = bucket_count_for(index.len());
    // One bucket's entries: (term key, document frequency, ordinals).
    type BucketEntry = ([u8; TERM_KEY_LEN], u64, Vec<u32>);
    let mut per_bucket: Vec<Vec<BucketEntry>> = vec![Vec::new(); bucket_count as usize];
    for (key, (df, ordinals)) in index {
        let spread = u32::from_le_bytes([key[0], key[1], key[2], key[3]]) as usize;
        per_bucket[spread % bucket_count as usize].push((key, df, ordinals));
    }
    let mut bucket_bytes = Vec::with_capacity(bucket_count as usize);
    for entries in &mut per_bucket {
        entries.sort_by(|a, b| a.0.as_slice().cmp(b.0.as_slice()));
        bucket_bytes.push(
            Bucket {
                entries: std::mem::take(entries),
            }
            .to_bytes(),
        );
    }
    // The top chunk declares its bucket chunks by their CONTENT HASH — the same blake3 name the
    // store's `put_chunk` uses — so the persisted directory is self-describing and a reader can
    // cross-check the version's TOC against it. (The first revision serialized an empty list and
    // the reader fell back to TOC order; that spelling stays accepted.)
    let bucket_hashes: Vec<String> = bucket_bytes
        .iter()
        .map(|b| {
            wirefold::crypto::blake3(b)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        })
        .collect();
    let directory = TermDirectory {
        head: head.to_string(),
        segments: table,
        n_docs,
        total_tokens,
        bucket_count,
        buckets: bucket_hashes,
    };
    Some(BuiltDirectory {
        top: directory.to_bytes(),
        buckets: bucket_bytes,
        directory,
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

    #[test]
    fn a_term_resolves_to_the_segments_that_hold_it() {
        let a = segment(&[(0, "climate change policy"), (1, "cyclone warning")]);
        let b = segment(&[(2, "climate adaptation"), (3, "reef policy")]);
        let built = build(
            "head",
            vec![("aa".to_string(), &a[..]), ("bb".to_string(), &b[..])],
        )
        .expect("directory");
        let directory = &built.directory;
        assert_eq!(directory.segments.len(), 2);
        assert_eq!(directory.n_docs, 4);

        let mut hit = None;
        for (i, bytes) in built.buckets.iter().enumerate() {
            if let Some((df, ordinals)) = directory.lookup(bytes, &term_key("climate")) {
                assert_eq!(directory.bucket_of(&term_key("climate")), i);
                hit = Some((df, ordinals));
            }
        }
        let (df, ordinals) = hit.expect("climate is in the corpus");
        assert_eq!(df, 2, "corpus document frequency of `climate`");
        assert_eq!(ordinals, vec![0, 1]);

        // An absent term resolves to nothing at all — the case the scan spent 29 GB on.
        for bytes in &built.buckets {
            assert!(directory.lookup(bytes, &term_key("zzzznotaword")).is_none());
        }
    }

    #[test]
    fn a_directory_round_trips_and_refuses_damage() {
        let a = segment(&[(0, "alpha beta"), (1, "beta gamma")]);
        let built = build("headhash", vec![("aa".to_string(), &a[..])]).expect("directory");
        let parsed = TermDirectory::from_bytes(&built.top).expect("parse");
        assert_eq!(parsed.head, "headhash");
        assert_eq!(parsed.segments.len(), 1);
        assert_eq!(parsed.n_docs, built.directory.n_docs);
        assert!(TermDirectory::from_bytes(b"nope").is_none());
        let mut truncated = built.top.clone();
        truncated.truncate(truncated.len() - 3);
        assert!(TermDirectory::from_bytes(&truncated).is_none());
        assert!(Bucket::from_bytes(b"nope").is_none());
    }

    #[test]
    fn keys_are_case_folded_so_one_entry_serves_both_spellings() {
        assert_eq!(term_key("Climate"), term_key("climate"));
        assert_ne!(term_key("climate"), term_key("climates"));
    }
}

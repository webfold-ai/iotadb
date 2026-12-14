//! # `doc_index` — the doc-id addressed index over a shard's metadata rows
//!
//! A search's postings side is addressed (the term directory, then the contiguous posting
//! pack), but reconstructing the hits' metadata still walked every metadata chunk of every
//! version in the shard's history looking for the ten wanted doc ids. Metadata rows live in
//! the version's data chunks (`Version::chunk_hashes`), concatenated in commit order, so the
//! only way to find one row was to read and split the whole stream.
//!
//! This module is the missing map: `doc_id -> (chunk, offset, length)` within one shard.
//!
//! * one **top chunk** per shard ref: the shard head it was built for, the metadata chunk
//!   table in walk order, the entry count, and the bucket chunk hash of every bucket;
//! * one **bucket chunk** per bucket: entries sorted by doc id, each carrying the start of its
//!   row as `(chunk ordinal, offset, length)`. A row is contiguous in the shard's metadata
//!   stream, so a row that straddles a chunk boundary continues into the NEXT chunk ordinal(s)
//!   in the top chunk's table: the length, not a fixed part list, says how far to read.
//!
//! A lookup is therefore: pick the bucket from the doc id, read ONE chunk, binary-search it,
//! then `pread` exactly that row's bytes (walking to the next chunk only when the row crosses
//! a boundary). It is an acceleration exactly like the term directory and the posting pack: the
//! manifest (and the metadata chunks it names) remains the source of truth. A missing, partial,
//! stale or malformed index is refused by the caller and the search falls back to the scan with
//! a visible reason; the index never narrows or alters a result.
//!
//! **Format revision 2 requires a rebuild.** Revision 1 named at most two parts per row, which
//! silently left out every row spanning three or more metadata chunks (38% of the rows on the
//! deployed 6M lake, whose older chunks were written with the small, 256-byte-average CDC
//! target). The version check refuses a revision-1 index, so `/lake/stats` reports the shard as
//! not current and `iotadb-corpus-ingest --build-docindex` rebuilds it; until then a search
//! falls back to the scan exactly as before.

/// Magic of the top (per-shard) doc-index chunk.
pub const DOC_INDEX_MAGIC: &[u8; 4] = b"LXD1";
/// Magic of a bucket chunk.
pub const DOC_INDEX_BUCKET_MAGIC: &[u8; 4] = b"LXDB";
/// Format revision of both chunk kinds. Revision 2 addresses a row as one span (see
/// [`DocEntry`]); a revision-1 index is refused and must be rebuilt.
pub const DOC_INDEX_VERSION: u32 = 2;

/// The longest metadata row a build will index; a longer row is left to the scan. The same
/// bound the metadata walk applies to one row, and the reason an entry's `len` is validated
/// before it sizes a buffer.
pub const MAX_ROW_BYTES: usize = 8 * 1024 * 1024;

/// One metadata row's address: the first chunk ordinal in the shard's table, the byte offset
/// inside it, and the row's total length. The row is contiguous in the metadata stream, so it
/// continues into the following chunk ordinals until `len` bytes have been read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocEntry {
    /// Ordinal of the first metadata chunk (into [`DocIndexTop::chunks`]).
    pub chunk: u32,
    /// Byte offset of the row inside `chunk`.
    pub offset: u32,
    /// Total bytes of the row, across as many chunks as it spans.
    pub len: u32,
}

impl DocEntry {
    /// A row starting at `(chunk, offset)` and spanning `len` bytes.
    #[must_use]
    pub fn span(chunk: u32, offset: u32, len: u32) -> Self {
        Self { chunk, offset, len }
    }

    /// Total bytes of the row.
    #[must_use]
    pub fn len(&self) -> u64 {
        u64::from(self.len)
    }

    /// Whether the entry addresses no bytes at all (never a valid row).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// A list of chunk hashes kept as their 32 raw bytes, not 64 hex characters.
///
/// The top chunk carries one metadata-chunk hash per chunk in the shard's history (about a
/// million per shard on the deployed lake). Materialising those as `String`s cost a `format!`
/// per BYTE and a heap allocation per hash on EVERY query; the search touches a handful of
/// ordinals, so the bytes are kept packed and only the ordinal it reads is spelled as hex.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HashVec {
    raw: Vec<u8>,
}

impl HashVec {
    /// Number of hashes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.raw.len() / 32
    }

    /// Whether the list is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    /// The hash at `ordinal` spelled as hex, allocating only this one.
    #[must_use]
    pub fn get_hex(&self, ordinal: usize) -> Option<String> {
        self.raw
            .get(ordinal.checked_mul(32)?..ordinal.checked_mul(32)?.checked_add(32)?)
            .map(hex32)
    }

    /// Whether the hash at `ordinal` is `hex` (64 lowercase hex characters).
    #[must_use]
    pub fn matches_hex(&self, ordinal: usize, hex: &str) -> bool {
        let Some(raw) = self
            .raw
            .get(ordinal.saturating_mul(32)..ordinal.saturating_mul(32).saturating_add(32))
        else {
            return false;
        };
        hex_to_32(hex).is_some_and(|want| want == raw)
    }

    /// Build from hex spellings, in order.
    #[must_use]
    pub fn from_hex<I: IntoIterator<Item = String>>(hashes: I) -> Self {
        let mut raw = Vec::new();
        for hash in hashes {
            match hex_to_32(&hash) {
                Some(bytes) => raw.extend_from_slice(&bytes),
                // A malformed hash is damage; keeping zeroes preserves ordinals so a later
                // comparison against the manifest refuses it instead of shifting the table.
                None => raw.extend_from_slice(&[0u8; 32]),
            }
        }
        Self { raw }
    }

    /// Every hash as hex, in order.
    pub fn iter_hex(&self) -> impl Iterator<Item = String> + '_ {
        self.raw.as_chunks::<32>().0.iter().map(|c| hex32(c))
    }

    fn push_raw(&mut self, raw: &[u8]) {
        self.raw.extend_from_slice(raw);
    }

    #[cfg(test)]
    pub(crate) fn set_hex(&mut self, ordinal: usize, hex: &str) {
        if let (Some(want), Some(slot)) = (
            hex_to_32(hex),
            self.raw.get_mut(ordinal * 32..ordinal * 32 + 32),
        ) {
            slot.copy_from_slice(&want);
        }
    }
}

/// One hash as 64 lowercase hex characters, with no per-byte `format!` allocation.
#[must_use]
pub fn hex32(raw: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(raw.len() * 2);
    for byte in raw {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    out
}

fn hex_to_32(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = (nibble(bytes[i * 2])? << 4) | nibble(bytes[i * 2 + 1])?;
    }
    Some(out)
}

/// The fixed part of a top chunk, resolved with small byte-range reads instead of reading the
/// whole thing. On the deployed lake one top is ~30 MB, and a search needs three things from
/// it: the head it was built for, the ordinal -> metadata-chunk table, and the bucket table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopHeader {
    /// The shard head version this index was built for.
    pub head: String,
    /// Number of metadata chunk hashes in the table.
    pub n_chunks: u64,
    /// Byte offset of the first metadata chunk hash (32 bytes each).
    pub chunks_at: u64,
    /// Byte offset of the entry count (u64), followed by the bucket count (u32).
    pub entries_at: u64,
    /// Number of buckets; always a power of two.
    pub bucket_count: u32,
    /// Byte offset of the first bucket hash (32 bytes each).
    pub buckets_at: u64,
}

impl TopHeader {
    /// Parse the header from `read(offset, len)` range reads. `None` on malformed input.
    pub fn read(read: &mut dyn FnMut(u64, usize) -> Option<Vec<u8>>) -> Option<Self> {
        let fixed = read(0, 12)?;
        if fixed.get(0..4)? != DOC_INDEX_MAGIC {
            return None;
        }
        if u32::from_le_bytes(fixed.get(4..8)?.try_into().ok()?) != DOC_INDEX_VERSION {
            return None;
        }
        let head_len = u32::from_le_bytes(fixed.get(8..12)?.try_into().ok()?) as usize;
        let head = String::from_utf8(read(12, head_len)?).ok()?;
        let count_at = 12u64.checked_add(head_len as u64)?;
        let n_chunks = u64::from_le_bytes(read(count_at, 8)?.try_into().ok()?);
        let chunks_at = count_at.checked_add(8)?;
        let entries_at = chunks_at.checked_add(n_chunks.checked_mul(32)?)?;
        let tail = read(entries_at, 12)?;
        let bucket_count = u32::from_le_bytes(tail.get(8..12)?.try_into().ok()?);
        if bucket_count == 0 || !bucket_count.is_power_of_two() {
            return None;
        }
        let buckets_at = entries_at.checked_add(12)?;
        Some(Self {
            head,
            n_chunks,
            chunks_at,
            entries_at,
            bucket_count,
            buckets_at,
        })
    }

    /// Byte offset of metadata chunk hash `ordinal`.
    #[must_use]
    pub fn chunk_at(&self, ordinal: usize) -> Option<u64> {
        if (ordinal as u64) >= self.n_chunks {
            return None;
        }
        self.chunks_at
            .checked_add((ordinal as u64).checked_mul(32)?)
    }

    /// Byte offset of bucket hash `bucket`.
    #[must_use]
    pub fn bucket_at(&self, bucket: usize) -> Option<u64> {
        if bucket >= self.bucket_count as usize {
            return None;
        }
        self.buckets_at
            .checked_add((bucket as u64).checked_mul(32)?)
    }
}

/// The top chunk: what a search needs to resolve a doc id to its metadata row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocIndexTop {
    /// The shard head version this index was built for. A search uses the index only when
    /// the head it is walking is this hash.
    pub head: String,
    /// The metadata chunk hashes in walk order; entries address them by ordinal.
    pub chunks: HashVec,
    /// Number of indexed rows.
    pub entries: u64,
    /// Number of buckets; `buckets.len() == bucket_count`.
    pub bucket_count: u32,
    /// Bucket chunk hash per bucket; empty string for a bucket with no entries.
    pub buckets: HashVec,
}

/// The bucket a doc id belongs to, for a given bucket count. Doc ids inside one shard differ
/// only in their low 32 bits; the mix keeps the buckets even while staying a pure function of
/// the id, so a rebuild is identical.
#[must_use]
pub fn bucket_of(doc_id: u64, bucket_count: u32) -> usize {
    let mixed = doc_id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (mixed as usize) % bucket_count.max(1) as usize
}

impl DocIndexTop {
    /// The bucket a doc id belongs to.
    #[must_use]
    pub fn bucket_of(&self, doc_id: u64) -> usize {
        bucket_of(doc_id, self.bucket_count)
    }

    /// Serialize the top chunk.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(DOC_INDEX_MAGIC);
        out.extend_from_slice(&DOC_INDEX_VERSION.to_le_bytes());
        push_str(&mut out, &self.head);
        out.extend_from_slice(&(self.chunks.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.chunks.raw);
        out.extend_from_slice(&self.entries.to_le_bytes());
        out.extend_from_slice(&self.bucket_count.to_le_bytes());
        out.extend_from_slice(&self.buckets.raw);
        out
    }

    /// Parse a top chunk. `None` on any malformed, truncated or wrong-magic input.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        if r.take(4)? != DOC_INDEX_MAGIC {
            return None;
        }
        if r.u32()? != DOC_INDEX_VERSION {
            return None;
        }
        let head = r.string()?;
        let n_chunks = usize::try_from(r.u64()?).ok()?;
        // Validate the count against the bytes that are actually left BEFORE allocating: a
        // declared count is untrusted input, and `with_capacity` on u64::MAX aborts the request
        // instead of returning None to the caller's fallback.
        if n_chunks.checked_mul(32)? > r.remaining() {
            return None;
        }
        let mut chunks = HashVec::default();
        for _ in 0..n_chunks {
            chunks.push_raw(r.take(32)?);
        }
        let entries = r.u64()?;
        let bucket_count = r.u32()?;
        if bucket_count == 0 || !bucket_count.is_power_of_two() {
            return None;
        }
        let bucket_count_usize = bucket_count as usize;
        if bucket_count_usize.checked_mul(32)? > r.remaining() {
            return None;
        }
        let mut buckets = HashVec::default();
        for _ in 0..bucket_count_usize {
            buckets.push_raw(r.take(32)?);
        }
        Some(Self {
            head,
            chunks,
            entries,
            bucket_count,
            buckets,
        })
    }
}

/// One bucket: entries sorted by doc id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DocBucket {
    /// `(doc id, entry)` sorted by doc id.
    pub entries: Vec<(u64, DocEntry)>,
}

impl DocBucket {
    /// Serialize the bucket chunk.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(DOC_INDEX_BUCKET_MAGIC);
        out.extend_from_slice(&DOC_INDEX_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        for (id, e) in &self.entries {
            out.extend_from_slice(&id.to_le_bytes());
            out.extend_from_slice(&e.chunk.to_le_bytes());
            out.extend_from_slice(&e.offset.to_le_bytes());
            out.extend_from_slice(&e.len.to_le_bytes());
        }
        out
    }

    /// Parse a bucket chunk. An unsorted bucket is refused: a binary search over it could
    /// miss a PRESENT doc id and report a narrower result as success.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let mut r = Reader::new(bytes);
        if r.take(4)? != DOC_INDEX_BUCKET_MAGIC {
            return None;
        }
        if r.u32()? != DOC_INDEX_VERSION {
            return None;
        }
        let n = usize::try_from(r.u64()?).ok()?;
        // One entry is id (8) + chunk (4) + offset (4) + length (4); validate against the
        // remaining bytes before allocating so a hostile count cannot abort the process.
        if n.checked_mul(20)? > r.remaining() {
            return None;
        }
        let mut entries = Vec::with_capacity(n);
        for _ in 0..n {
            let id = r.u64()?;
            let chunk = r.u32()?;
            let offset = r.u32()?;
            let len = r.u32()?;
            if len == 0 || len as usize > MAX_ROW_BYTES {
                return None;
            }
            entries.push((id, DocEntry { chunk, offset, len }));
        }
        if !entries.windows(2).all(|w| w[0].0 < w[1].0) {
            return None;
        }
        Some(DocBucket { entries })
    }

    /// Binary search for `doc_id`. `None` is trustworthy only because [`Self::from_bytes`]
    /// refuses an unsorted bucket.
    #[must_use]
    pub fn lookup(&self, doc_id: u64) -> Option<DocEntry> {
        self.entries
            .binary_search_by(|(id, _)| id.cmp(&doc_id))
            .ok()
            .map(|i| self.entries[i].1)
    }
}

/// The number of buckets for `entries`: about 4096 rows per bucket, a power of two, never
/// fewer than 16 or more than 65536. One bucket is one chunk, so this is the granularity of
/// the addressed read.
#[must_use]
pub fn bucket_count_for(entries: usize) -> u32 {
    let want = (entries / 4096).max(16);
    want.next_power_of_two().clamp(16, 65536) as u32
}

/// What a build produced: the top chunk bytes and the bucket chunk bytes in bucket order.
#[derive(Debug)]
pub struct BuiltDocIndex {
    /// The top chunk, ready to be filed in a TOC.
    pub top: Vec<u8>,
    /// The bucket chunks, index = bucket ordinal.
    pub buckets: Vec<Vec<u8>>,
    /// The parsed top chunk (its `buckets` field is filled here from the bucket content
    /// hashes, because the bytes are known before the lake names them).
    pub index: DocIndexTop,
}

/// Build a doc index over `chunks` (metadata chunk hashes in walk order) and `entries`
/// (doc id, address), which must already be de-duplicated and free of unindexable ids.
#[must_use]
pub fn build(head: &str, chunks: Vec<String>, entries: Vec<(u64, DocEntry)>) -> BuiltDocIndex {
    let bucket_count = bucket_count_for(entries.len());
    let total_entries = entries.len() as u64;
    let mut per_bucket: Vec<Vec<(u64, DocEntry)>> = vec![Vec::new(); bucket_count as usize];
    for (id, entry) in entries {
        let mixed = id.wrapping_mul(0x9E37_79B9_7F4A_7C15) as usize;
        per_bucket[mixed % bucket_count as usize].push((id, entry));
    }
    let mut bucket_bytes = Vec::with_capacity(bucket_count as usize);
    for rows in &mut per_bucket {
        rows.sort_by_key(|(id, _)| *id);
        bucket_bytes.push(
            DocBucket {
                entries: std::mem::take(rows),
            }
            .to_bytes(),
        );
    }
    let bucket_hashes = HashVec::from_hex(bucket_bytes.iter().map(|b| {
        wirefold::crypto::blake3(b)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    }));
    let index = DocIndexTop {
        head: head.to_string(),
        chunks: HashVec::from_hex(chunks),
        entries: total_entries,
        bucket_count,
        buckets: bucket_hashes,
    };
    BuiltDocIndex {
        top: index.to_bytes(),
        buckets: bucket_bytes,
        index,
    }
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
    /// Bytes not consumed yet; the bound every declared count is checked against.
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.at)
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

impl BuiltDocIndex {
    /// `(doc id, entry)` pairs, reconstructed from the buckets for the tests.
    #[cfg(test)]
    fn indexed_rows(&self) -> Vec<(u64, DocEntry)> {
        let mut out = Vec::new();
        for bytes in &self.buckets {
            out.extend(DocBucket::from_bytes(bytes).expect("bucket").entries);
        }
        out.sort_by_key(|(id, _)| *id);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_doc_id_resolves_to_its_row_and_an_absent_one_to_nothing() {
        let entries = vec![
            (1u64, DocEntry::span(0, 0, 10)),
            (2, DocEntry::span(0, 10, 10)),
            (99, DocEntry::span(0, 20, 12)),
        ];
        let built = build("head", vec!["aa".repeat(32), "bb".repeat(32)], entries);
        assert_eq!(built.index.entries, 3);
        for (i, bytes) in built.buckets.iter().enumerate() {
            let bucket = DocBucket::from_bytes(bytes).expect("bucket");
            for (id, want) in built.indexed_rows() {
                if built.index.bucket_of(id) == i {
                    assert_eq!(bucket.lookup(id), Some(want));
                }
            }
            assert_eq!(bucket.lookup(u64::MAX), None);
        }
    }

    /// A declared count is untrusted: it must be bounded by the bytes actually present before
    /// any allocation, or a malformed index aborts the request instead of falling back.
    #[test]
    fn absurd_declared_counts_are_refused_before_allocating() {
        let top = |n_chunks: u64, payload: &[u8]| {
            let mut out = Vec::new();
            out.extend_from_slice(DOC_INDEX_MAGIC);
            out.extend_from_slice(&DOC_INDEX_VERSION.to_le_bytes());
            push_str(&mut out, "head");
            out.extend_from_slice(&n_chunks.to_le_bytes());
            out.extend_from_slice(payload);
            out
        };
        assert!(
            DocIndexTop::from_bytes(&top(u64::MAX, &[])).is_none(),
            "u64::MAX chunks"
        );
        assert!(
            DocIndexTop::from_bytes(&top(1_000_000, &[])).is_none(),
            "too large for the payload"
        );
        assert!(
            DocIndexTop::from_bytes(&top(1, &[])).is_none(),
            "one past the buffer"
        );
        assert!(
            DocIndexTop::from_bytes(&top((usize::MAX as u64 / 32) + 1, &[])).is_none(),
            "count * 32 overflows usize"
        );

        let bucket = |n: u64, payload: &[u8]| {
            let mut out = Vec::new();
            out.extend_from_slice(DOC_INDEX_BUCKET_MAGIC);
            out.extend_from_slice(&DOC_INDEX_VERSION.to_le_bytes());
            out.extend_from_slice(&n.to_le_bytes());
            out.extend_from_slice(payload);
            out
        };
        assert!(
            DocBucket::from_bytes(&bucket(u64::MAX, &[])).is_none(),
            "u64::MAX rows"
        );
        assert!(
            DocBucket::from_bytes(&bucket(1_000_000, &[])).is_none(),
            "too large for the payload"
        );
        assert!(
            DocBucket::from_bytes(&bucket(1, &[])).is_none(),
            "one past the buffer"
        );
        assert!(
            DocBucket::from_bytes(&bucket((usize::MAX as u64 / 20) + 1, &[])).is_none(),
            "count * 20 overflows usize"
        );
        // The bound is exact, not merely conservative: one minimal entry parses.
        let mut one = 7u64.to_le_bytes().to_vec();
        one.extend_from_slice(&0u32.to_le_bytes());
        one.extend_from_slice(&0u32.to_le_bytes());
        one.extend_from_slice(&4u32.to_le_bytes());
        assert_eq!(
            DocBucket::from_bytes(&bucket(1, &one))
                .unwrap()
                .entries
                .len(),
            1
        );
        // A zero-length address is never a valid row.
        let mut zero = one.clone();
        let n = zero.len();
        zero[n - 4..].copy_from_slice(&0u32.to_le_bytes());
        assert!(DocBucket::from_bytes(&bucket(1, &zero)).is_none());
    }

    /// The fixed header is read with small range reads in the search path; its offsets must
    /// agree with the full parse, or the search would read a different field than it thinks.
    #[test]
    fn the_header_offsets_agree_with_the_full_parse() {
        let chunks: Vec<String> = (0..1000u64).map(|i| format!("{i:064x}")).collect();
        let buckets: Vec<String> = (0..16u64).map(|i| format!("{:064x}", i + 7)).collect();
        let top = DocIndexTop {
            head: "the-head".to_string(),
            chunks: HashVec::from_hex(chunks.clone()),
            entries: 5,
            bucket_count: 16,
            buckets: HashVec::from_hex(buckets.clone()),
        };
        let bytes = top.to_bytes();
        let header = TopHeader::read(&mut |offset, len| {
            let start = usize::try_from(offset).ok()?;
            bytes
                .get(start..start.checked_add(len)?)
                .map(<[u8]>::to_vec)
        })
        .expect("header");
        assert_eq!(header.head, "the-head");
        assert_eq!(header.n_chunks, 1000);
        assert_eq!(header.bucket_count, 16);
        assert_eq!(header.entries_at, header.chunks_at + 1000 * 32);
        let read_hash = |at: u64| {
            let start = at as usize;
            hex32(&bytes[start..start + 32])
        };
        assert_eq!(read_hash(header.chunk_at(42).unwrap()), chunks[42]);
        assert_eq!(read_hash(header.bucket_at(3).unwrap()), buckets[3]);
        assert!(header.chunk_at(1000).is_none());
        assert!(header.bucket_at(16).is_none());
    }

    #[test]
    fn a_bucket_round_trips_and_refuses_damage() {
        let built = build("h", vec![], vec![(7, DocEntry::span(3, 4, 5 * 64))]);
        let parsed = DocIndexTop::from_bytes(&built.top).expect("top");
        assert_eq!(parsed.head, "h");
        assert_eq!(parsed.bucket_count, 16);
        let bucket = DocBucket::from_bytes(&built.buckets[parsed.bucket_of(7)]).expect("bucket");
        assert_eq!(bucket.lookup(7), Some(DocEntry::span(3, 4, 5 * 64)));
        assert!(DocIndexTop::from_bytes(b"nope").is_none());
        assert!(DocBucket::from_bytes(b"nope").is_none());
        let mut truncated = built.top.clone();
        truncated.truncate(truncated.len() - 2);
        assert!(DocIndexTop::from_bytes(&truncated).is_none());
        // An unsorted bucket is damage, never an absence.
        let mut unsorted = DocBucket {
            entries: vec![(2, DocEntry::span(0, 0, 1)), (1, DocEntry::span(0, 0, 1))],
        }
        .to_bytes();
        // Fix the header count is already 2; just parse it.
        assert!(DocBucket::from_bytes(&unsorted).is_none());
        unsorted.clear();
        assert!(DocBucket::from_bytes(&unsorted).is_none());
    }
}

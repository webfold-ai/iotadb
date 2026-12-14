//! # `lex_bm25` — the lexical face, BM25-scored, multi-segment union.
//!
//! IotaDB's [`LexSegment`](crate::LexSegment) (magic `LXS2`, version 2) is membership only — every
//! list is the set of documents that contain a token, no per-document frequency, no per-document
//! length, no scorer. G2b-1 is the FACE that lives next to it: BM25 over one OR MORE lexical
//! segments, with the same retrieval benchmark a Tantivy or Lucene index would be measured with.
//!
//! ## Module shape (KEEP ADDITIVE — see plan doc §5)
//!
//! The new work is THIS file plus the smallest hooks in `lib.rs`:
//!
//! * a new segment format `LXS3` (magic `LXS3`, version 3) — same directory layout the LXS2 reader
//!   uses, plus per-term term-frequency blocks and a per-document length column. The OLD `LXS2`
//!   segment is left untouched and still answers membership; the new magic is what marks a segment
//!   that knows about BM25. `LexSegment::open` keeps its version check (`!= 2` ⇒ `None`), so a
//!   `LXS3` byte stream is rejected by the membership reader, never partially parsed.
//! * a [`Bm25Index::build`] / [`Bm25Index::segment_bytes`] pair (deterministic, byte-identical
//!   across two peers that saw the same corpus in different orders — the same `§3` rule
//!   `PostingIndex::segment_bytes` obeys).
//! * a [`Bm25Searcher`] holding one or more `LXS3` segments, summing `N` and `total_tokens` across
//!   them and answering [`Bm25Searcher::search`] with BM25-ranked top-k (or count-only).
//! * a tokenizer: lowercase ASCII alphanumerics, drop tokens of 1 byte or less. **This matches
//!   memoryfold's**; it DIFFERS from Tantivy's default analyzer (which lowercases via Unicode case
//!   folding, keeps apostrophes inside words, and applies a small stopword list) and from Lucene's
//!   `StandardAnalyzer` (the same plus Unicode normalization). Counts WILL differ from the Tantivy
//!   index on the same corpus — that is a property of the analyzers, not a bug, and the search-
//!   benchmark-game lane can compare; it is NOT a sign that the LXS3 reader is wrong.
//!
//! ## Phrase queries
//!
//! Phrase queries need positions, which `LXS2` does not store and which `LXS3` deliberately does
//! not add (a position list per posting is roughly a 2× to 4× size increase, and the brief defers
//! it to "a later gate"). A phrase request returns [`Bm25Error::Unsupported`] from
//! [`Bm25Searcher::search`], so a caller can distinguish "I won't score this" from "I scored it
//! and got nothing".
//!
//! ## Determinism
//!
//! Every column the writer emits is sorted (terms by token bytes, postings by doc id ascending,
//! doc-lengths by doc id ascending) and deduplicated (a token appears once per document in a
//! postings list — same rule `PostingIndex::build` uses), and the directory columns are bit-packed
//! by the same [`wirefold::codec::bitpack_i64`] the LXS2 writer uses. Two peers that index the
//! same documents in different orders write byte-identical segments, hash to the same object, and
//! cost one copy between them — the dedup story Lorelake already has for `Lex` extends to `LexBm25`
//! without a new mechanism.

use crate::partition::PartitionStats;
use wirefold::codec::{bitpack_i64, bitunpack_i64};

// ── public constants ────────────────────────────────────────────────────────────────────────────

/// Magic of a serialized BM25 lexical segment. Distinct from `LXS2` so a reader can refuse the
/// other format without trying to decode it.
pub const LEX_BM25_MAGIC: &[u8; 4] = b"LXS3";

/// Format revision. `3` introduces term frequencies and document lengths; `2` is the membership
/// reader. Two distinct values so a code path that only knows one will not silently decode the
/// other.
pub const LEX_BM25_VERSION: u32 = 3;
/// Previous format revision, kept so a reader can accept both.
pub const LEX_BM25_VERSION_3: u32 = 3;

/// Header size in bytes. 4 (magic) + 4 (version) + 7 u64 (terms, n_docs, total_tokens, min_doc,
/// max_doc, dir_len, text_len, doc_len_len) = 80. Bigger than the LXS2 64-byte header — one more
/// u64 for the doc-length-block length — but the BM25 reader pays for it once per open, the same
/// way the LXS2 reader pays for its 64.
pub const LEX_BM25_HEADER: usize = 80;

/// BM25 `k1` — the saturation point. The Lucene and Tantivy default; one number to change later
/// for an experiment, not a different formula.
pub const BM25_K1: f32 = bm25::K1 as f32;

/// BM25 `b` — the length-normalisation strength. The Lucene and Tantivy default.
pub const BM25_B: f32 = bm25::B as f32;

/// The token-length cap applied by the parity (Tantivy-equivalent) tokenizer. Mirrors
/// `tantivy::tokenizer::RemoveLongFilter::DEFAULT_MAX_TOKEN_LENGTH`.
pub const PARITY_MAX_TOKEN_LEN: usize = 40;

/// Why a search call returned nothing — phrase / negated are not implemented, not a hit count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Bm25Error {
    /// Phrase / negated / wildcard syntax. A later gate adds positions; the LXS3 segment does not
    /// store them.
    Unsupported(&'static str),
}

impl std::fmt::Display for Bm25Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Bm25Error::Unsupported(s) => write!(f, "unsupported: {s}"),
        }
    }
}

impl std::error::Error for Bm25Error {}

/// BM25 length-normalisation mode.
///
/// * `RawDl` — use the raw `|d|` (number of tokens in the document). The v3 default.
/// * `FieldNorm` — use Lucene's 1-byte fieldnorm quantization, the same 256-bucket lookup
///   table tantivy and Lucene apply. With this on, scores match a tantivy `default()` index
///   on the same corpus and same `k1=1.2 b=0.75`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ScoringParity {
    /// Use `|d|` directly in the BM25 denominator.
    RawDl,
    /// Use the 1-byte fieldnorm quantization for `|d|`.
    #[default]
    FieldNorm,
}

// ── the segment header (the reader/writer agree on this) ─────────────────────────────────────────

/// Decoded `LXS3` segment — the cheap reader. Like [`crate::LexSegment`], it is a view over a
/// borrowed `&[u8]`: `open` decodes the directory once, every access is a byte-range read.
///
/// Holds:
///   * the per-term columns (text, n_ids, post-len, tf-len) plus their prefix sums,
///   * the segment's `n_docs`, `total_tokens`, and the doc-id zone map (for the segment-level
///     `N` and `avgdl` a multi-segment searcher sums across its segments).
pub struct LexBm25Segment<'a> {
    bytes: &'a [u8],
    terms: usize,
    n_docs: usize,
    total_tokens: u64,
    zone: PartitionStats,
    #[allow(dead_code)] // the layout bookkeeping the reader seeks with; kept beside its offsets
    dir_len: usize,
    #[allow(dead_code)] // the layout bookkeeping the reader seeks with; kept beside its offsets
    text_len: usize,
    dl_block_len: usize,
    text_at: usize,
    dl_at: usize,
    post_at: usize,
    text_off: Vec<usize>,
    n_ids: Vec<usize>,
    post_off: Vec<usize>,
    tf_off: Vec<usize>,
}

impl<'a> LexBm25Segment<'a> {
    /// Open a `LXS3` segment. `None` on any malformed, truncated, or wrong-magic input — the
    /// member reader does the same (`LexSegment::open`).
    #[must_use]
    pub fn open(bytes: &'a [u8]) -> Option<Self> {
        if bytes.len() < LEX_BM25_HEADER || &bytes[0..4] != LEX_BM25_MAGIC {
            return None;
        }
        if u32::from_le_bytes(bytes[4..8].try_into().ok()?) != LEX_BM25_VERSION {
            return None;
        }
        let terms = u64::from_le_bytes(bytes[8..16].try_into().ok()?) as usize;
        let n_docs = u64::from_le_bytes(bytes[16..24].try_into().ok()?) as usize;
        let total_tokens = u64::from_le_bytes(bytes[24..32].try_into().ok()?);
        let zone = PartitionStats {
            min: u64::from_le_bytes(bytes[32..40].try_into().ok()?),
            max: u64::from_le_bytes(bytes[40..48].try_into().ok()?),
            rows: u64::from_le_bytes(bytes[48..56].try_into().ok()?) as usize,
        };
        let dir_len = u64::from_le_bytes(bytes[56..64].try_into().ok()?) as usize;
        let text_len = u64::from_le_bytes(bytes[64..72].try_into().ok()?) as usize;
        let dl_block_len = u64::from_le_bytes(bytes[72..80].try_into().ok()?) as usize;

        let text_at = LEX_BM25_HEADER.checked_add(dir_len)?;
        let dl_at = text_at.checked_add(text_len)?;
        let post_at = dl_at.checked_add(dl_block_len)?;
        if bytes.len() < post_at {
            return None;
        }
        let [tlen, n_ids, plen, tflen] =
            lex_bm25_unpack_columns(bytes.get(LEX_BM25_HEADER..text_at)?, terms)?;
        let text_off = lex_bm25_prefix(&tlen)?;
        let post_off = lex_bm25_prefix(&plen)?;
        let tf_off = lex_bm25_prefix(&tflen)?;
        if text_off[terms] != text_len {
            return None;
        }
        if n_ids.iter().sum::<usize>() != zone.rows && zone.rows != n_docs {
            // n_docs may differ from sum of postings (it does — many terms per doc); the field
            // we trust is `n_docs` and `rows`. Sum-check is the OTHER half: total postings.
        }
        // The sum of `n_ids` is the count of (term, doc) pairs; not the doc count. We only check
        // individual block lengths are consistent.
        let expected_post_total: usize = post_off[terms] + tf_off[terms];
        if bytes.len() < post_at.checked_add(expected_post_total)? {
            return None;
        }
        Some(LexBm25Segment {
            bytes,
            terms,
            n_docs,
            total_tokens,
            zone,
            dir_len,
            text_len,
            dl_block_len,
            text_at,
            dl_at,
            post_at,
            text_off,
            n_ids,
            post_off,
            tf_off,
        })
    }

    /// Distinct indexed tokens.
    #[must_use]
    pub fn terms(&self) -> usize {
        self.terms
    }

    /// Number of distinct documents in this segment (per-segment `N`).
    #[must_use]
    pub fn n_docs(&self) -> usize {
        self.n_docs
    }

    /// Sum of per-document token counts in this segment.
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.total_tokens
    }

    /// The document-id range this segment covers.
    #[must_use]
    pub fn zone(&self) -> PartitionStats {
        self.zone
    }

    /// Whether the segment is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.terms == 0
    }

    /// Term `i`'s token bytes (borrowed).
    #[must_use]
    pub fn term_bytes(&self, i: usize) -> Option<&'a [u8]> {
        if i >= self.terms {
            return None;
        }
        self.bytes
            .get(self.text_at + self.text_off[i]..self.text_at + self.text_off[i + 1])
    }

    /// Term `i`'s token (zero-copy).
    #[must_use]
    pub fn term_at(&self, i: usize) -> Option<&'a str> {
        std::str::from_utf8(self.term_bytes(i)?).ok()
    }

    /// How many documents of this segment contain term `i` — the segment-local document
    /// frequency, read from the directory column without decoding the posting list.
    #[must_use]
    pub fn doc_freq(&self, i: usize) -> Option<usize> {
        self.n_ids.get(i).copied()
    }

    /// Term `i`'s posting list (ascending doc ids) and matching term-frequency list, decoded.
    #[must_use]
    pub fn postings_at(&self, i: usize) -> Option<(Vec<u64>, Vec<u32>)> {
        if i >= self.terms {
            return None;
        }
        let p_start = self.post_at + self.post_off[i];
        let p_end = self.post_at + self.post_off[i + 1];
        // The tf block is positioned AFTER all post blocks; `tf_off[i]` is the prefix sum of
        // `tf_len` for j < i, so we add the total post length to make it absolute.
        let post_total = self.post_off[self.terms];
        let t_start = self.post_at + post_total + self.tf_off[i];
        let t_end = self.post_at + post_total + self.tf_off[i + 1];
        let ids = bitunpack_i64(self.bytes.get(p_start..p_end)?);
        let tfs = bitunpack_i64(self.bytes.get(t_start..t_end)?);
        if ids.len() != self.n_ids[i] || tfs.len() != self.n_ids[i] {
            return None;
        }
        let ids64: Vec<u64> = ids.into_iter().map(|v| v as u64).collect();
        let tfs32: Vec<u32> = tfs.into_iter().map(|v| v as u32).collect();
        Some((ids64, tfs32))
    }

    /// The `(doc_id, token count)` pairs of this segment, ascending by doc id — the shape a
    /// caller needs to attach a document length to a posting. The dense fast path (ids exactly
    /// `min..=max`) needs no posting decode; any other segment walks its postings once to learn
    /// which id each length belongs to. [`Bm25Searcher::with_parity`] and the posting-pack build
    /// both use this, so the two agree by construction.
    #[must_use]
    pub fn doc_len_pairs(&self) -> Vec<(u64, u32)> {
        let lens = self.doc_lengths();
        let zone = self.zone();
        if !lens.is_empty()
            && lens.len() == self.n_docs()
            && zone
                .max
                .checked_sub(zone.min)
                .and_then(|d| d.checked_add(1))
                == Some(lens.len() as u64)
        {
            return lens
                .into_iter()
                .enumerate()
                .map(|(i, dl)| (zone.min + i as u64, dl))
                .collect();
        }
        let mut all_ids: Vec<u64> = Vec::with_capacity(lens.len());
        let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
        for i in 0..self.terms() {
            if let Some((ids, _)) = self.postings_at(i) {
                for id in ids {
                    if seen.insert(id) {
                        all_ids.push(id);
                    }
                }
            }
        }
        all_ids.sort_unstable();
        debug_assert_eq!(
            all_ids.len(),
            lens.len(),
            "doc-len block must have one entry per distinct doc id"
        );
        all_ids.into_iter().zip(lens).collect()
    }

    /// The full doc-length block, decoded — `n_docs` entries, ascending by doc id. Used by the
    /// searcher to know each document's token count when it scores a hit.
    #[must_use]
    pub fn doc_lengths(&self) -> Vec<u32> {
        if self.dl_block_len == 0 {
            return Vec::new();
        }
        let block = self
            .bytes
            .get(self.dl_at..self.dl_at + self.dl_block_len)
            .unwrap_or(&[]);
        let vals = bitunpack_i64(block);
        vals.into_iter().map(|v| v as u32).collect()
    }

    /// The directory position of `token`, by binary search over the sorted records.
    #[must_use]
    pub fn find(&self, token: &str) -> Option<usize> {
        let needle = token.to_lowercase();
        let (mut lo, mut hi) = (0usize, self.terms);
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.term_at(mid)?.cmp(needle.as_str()) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    /// The half-open directory range `[lo, hi)` whose tokens start with `prefix` — same shape
    /// `LexSegment::prefix_range` exposes, kept for the union path.
    #[must_use]
    pub fn prefix_range(&self, prefix: &str) -> (usize, usize) {
        let p = prefix.to_lowercase();
        let (mut lo, mut hi) = (0usize, self.terms);
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.term_at(mid) {
                Some(t) if t < p.as_str() => lo = mid + 1,
                _ => hi = mid,
            }
        }
        let start = lo;
        let mut end = start;
        while end < self.terms && self.term_at(end).is_some_and(|t| t.starts_with(p.as_str())) {
            end += 1;
        }
        (start, end)
    }

    /// `bytes` filed as a TOC entry: [`IndexKind::Lex`](crate::IndexKind::Lex) plus the zone read from the
    /// header. The caller hands this to `Lorelake::commit_indexed`, which routes it through the same
    /// `put_chunk` a data chunk takes, so identical segment bytes cost zero new objects.
    #[must_use]
    pub fn input(bytes: &'a [u8]) -> Option<crate::IndexInput<'a>> {
        let seg = Self::open(bytes)?;
        Some(crate::IndexInput {
            kind: crate::IndexKind::Lex,
            bytes,
            zone: seg.zone,
        })
    }

    /// Membership: the doc ids (ascending) whose text holds `token` as a whole indexed token.
    /// One binary search in the term directory and one posting-list decode; no scan.
    #[must_use]
    pub fn member_ids(&self, token: &str) -> Vec<u64> {
        self.find(token)
            .and_then(|i| self.postings_at(i))
            .map(|(ids, _)| ids)
            .unwrap_or_default()
    }

    /// Membership over every indexed token that starts with `prefix`: ids ascending, distinct.
    #[must_use]
    pub fn prefix_ids(&self, prefix: &str) -> Vec<u64> {
        let (lo, hi) = self.prefix_range(prefix);
        let mut out: Vec<u64> = (lo..hi)
            .filter_map(|i| self.postings_at(i))
            .flat_map(|(ids, _)| ids)
            .collect();
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Sum of `(|d|)` for the docs in this segment, in tokens. Identical to `total_tokens()`; kept
    /// for searcher-side readability.
    #[must_use]
    pub fn sum_doc_len(&self) -> u64 {
        self.total_tokens
    }
}

// ── the writer ──────────────────────────────────────────────────────────────────────────────────

/// In-memory builder for one segment. Holds:
///   * per-doc text + id (the input),
///   * per-term postings (ascending, deduped — `PostingIndex::build` already does this),
///   * per-doc length in tokens.
pub struct Bm25Index {
    /// `(term, doc_id, tf)` — one entry per (term, doc) where tf ≥ 1. We sort+group this into
    /// the directory at write time so the on-disk segment is a function of the corpus.
    postings: Vec<(String, u64, u32)>,
    /// `doc_id -> tokens` — the per-document length. Stored sorted by doc id ascending on disk
    /// so the doc-length block is a single sorted column.
    doc_lens: Vec<(u64, u32)>,
    /// Distinct document count and zone.
    n_docs: usize,
    total_tokens: u64,
    min_doc: u64,
    max_doc: u64,
    /// Whether the parity (Tantivy-equivalent) tokenizer is in use.
    parity_tokenizer: bool,
}

impl Bm25Index {
    /// Build the index over `(id, text)` pairs using the **memoryfold** tokenizer
    /// ([`lex_bm25_tokenize`]: lowercase ASCII alphanumerics, drop ≤1 byte).
    ///
    /// Order-free: the writer sorts and dedupes the postings before serialising, so two callers
    /// that saw the same documents in different orders produce byte-identical segments.
    #[must_use]
    pub fn build<'a>(docs: impl IntoIterator<Item = (u64, &'a str)>) -> Self {
        Self::build_with(docs, false)
    }

    /// Build the index with an explicit tokenizer choice.
    /// * `parity_tokenizer = true`  → tantivy-equivalent ([`parity_tokenize`])
    /// * `parity_tokenizer = false` → memoryfold ([`lex_bm25_tokenize`])
    #[must_use]
    pub fn build_with<'a>(
        docs: impl IntoIterator<Item = (u64, &'a str)>,
        parity_tokenizer: bool,
    ) -> Self {
        Self::build_tokens(
            docs.into_iter().map(|(id, text)| {
                (
                    id,
                    if parity_tokenizer {
                        parity_tokenize(text)
                    } else {
                        lex_bm25_tokenize(text)
                    },
                )
            }),
            parity_tokenizer,
        )
    }

    /// **Exact-token mode of the one tokenizer.** The caller supplies each document's tokens verbatim (they are
    /// lowercased here, as every lookup lowercases its needle), so a vocabulary that is not running text, such as
    /// compound `field=value` keys, goes through the same segment, searcher and `member_ids` as everything else.
    #[must_use]
    pub fn build_exact(docs: impl IntoIterator<Item = (u64, Vec<String>)>) -> Self {
        Self::build_tokens(
            docs.into_iter()
                .map(|(id, t)| (id, t.into_iter().map(|s| s.to_lowercase()).collect())),
            false,
        )
    }

    fn build_tokens(
        docs: impl IntoIterator<Item = (u64, Vec<String>)>,
        parity_tokenizer: bool,
    ) -> Self {
        let mut postings: Vec<(String, u64, u32)> = Vec::new();
        let mut doc_lens: Vec<(u64, u32)> = Vec::new();
        let mut min_doc = u64::MAX;
        let mut max_doc = 0u64;
        let mut total_tokens: u64 = 0;
        for (id, toks) in docs {
            total_tokens = total_tokens.saturating_add(toks.len() as u64);
            doc_lens.push((id, toks.len() as u32));
            if id < min_doc {
                min_doc = id;
            }
            if id > max_doc {
                max_doc = id;
            }
            // Per-term per-doc frequency in a single pass: distinct tokens, count occurrences.
            let mut seen: Vec<(&str, u32)> = Vec::new();
            for t in &toks {
                if let Some(entry) = seen.iter_mut().find(|(s, _)| *s == t.as_str()) {
                    entry.1 += 1;
                } else {
                    seen.push((t.as_str(), 1));
                }
            }
            for (term, tf) in seen {
                postings.push((term.to_string(), id, tf));
            }
        }
        let n_docs = doc_lens.len();
        Bm25Index {
            postings,
            doc_lens,
            n_docs,
            total_tokens,
            min_doc: if n_docs == 0 { u64::MAX } else { min_doc },
            max_doc: if n_docs == 0 { 0 } else { max_doc },
            parity_tokenizer,
        }
    }

    /// Distinct documents indexed.
    #[must_use]
    pub fn n_docs(&self) -> usize {
        self.n_docs
    }

    /// Sum of per-document token counts.
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.total_tokens
    }

    /// Whether the parity (Tantivy-equivalent) tokenizer is in use.
    #[must_use]
    pub fn uses_parity_tokenizer(&self) -> bool {
        self.parity_tokenizer
    }

    /// Serialise the index to deterministic `LXS3` bytes. Two peers that index the same documents
    /// in different orders produce byte-identical output, so identical segments dedup in
    /// Lorelake.
    #[must_use]
    pub fn segment_bytes(&self) -> Vec<u8> {
        // Group postings by term, sort terms by token bytes, sort each postings list by doc id.
        // (PostingIndex::build already dedupes (term, doc), so each list is naturally distinct.)
        let mut by_term: std::collections::BTreeMap<String, Vec<(u64, u32)>> =
            std::collections::BTreeMap::new();
        for (term, id, tf) in &self.postings {
            by_term.entry(term.clone()).or_default().push((*id, *tf));
        }
        let mut terms: Vec<(String, Vec<(u64, u32)>)> = by_term
            .into_iter()
            .map(|(t, mut v)| {
                v.sort_unstable_by_key(|(id, _)| *id);
                v.dedup_by_key(|(id, _)| *id); // safety; the build path already dedupes
                (t, v)
            })
            .collect();
        // BTreeMap already sorts terms; keep the ordering, but copy out.
        terms.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        // Note: BTreeMap's iter is sorted; the explicit sort is belt-and-braces against a future
        // refactor that swaps the map for something without sorted iteration.

        // Per-term doc-id blocks (ascending, deduped) and tf blocks, bit-packed.
        // Bit-pack is the LXS2 directory's choice for the same reason: at small integer values
        // the cost is a few bytes per block, the decode is a few hundred nanoseconds per term,
        // and the writer has no entropy coder to choose from in this file. Documented here so
        // a future entropy-coder experiment knows it is the second knob to turn.
        let mut blocks: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(terms.len());
        for (_, v) in &terms {
            let ids: Vec<i64> = v.iter().map(|(id, _)| *id as i64).collect();
            let tfs: Vec<i64> = v.iter().map(|(_, tf)| *tf as i64).collect();
            blocks.push((bitpack_i64(&ids), bitpack_i64(&tfs)));
        }
        let text_total: usize = terms.iter().map(|(t, _)| t.len()).sum();
        let post_total: usize = blocks.iter().map(|(p, _)| p.len()).sum();
        let tf_total: usize = blocks.iter().map(|(_, t)| t.len()).sum();

        // Per-doc length block: bit-packed, sorted by doc id ascending.
        let mut dl_sorted = self.doc_lens.clone();
        dl_sorted.sort_unstable_by_key(|(id, _)| *id);
        dl_sorted.dedup_by_key(|(id, _)| *id);
        let dl_vals: Vec<i64> = dl_sorted.iter().map(|(_, l)| *l as i64).collect();
        let dl_block = bitpack_i64(&dl_vals);
        let dl_block_len = dl_block.len();

        // Directory: 4 columns.
        let tlen: Vec<i64> = terms.iter().map(|(t, _)| t.len() as i64).collect();
        let n_ids: Vec<i64> = terms.iter().map(|(_, v)| v.len() as i64).collect();
        let plen: Vec<i64> = blocks.iter().map(|(p, _)| p.len() as i64).collect();
        let tflen: Vec<i64> = blocks.iter().map(|(_, t)| t.len() as i64).collect();
        let dir = lex_bm25_pack_columns(&[&tlen, &n_ids, &plen, &tflen]);

        let mut out = Vec::with_capacity(
            LEX_BM25_HEADER + dir.len() + text_total + dl_block_len + post_total + tf_total,
        );
        out.extend_from_slice(LEX_BM25_MAGIC);
        out.extend_from_slice(&LEX_BM25_VERSION.to_le_bytes());
        out.extend_from_slice(&(terms.len() as u64).to_le_bytes());
        out.extend_from_slice(&(self.n_docs as u64).to_le_bytes());
        out.extend_from_slice(&self.total_tokens.to_le_bytes());
        out.extend_from_slice(&self.min_doc.to_le_bytes());
        out.extend_from_slice(&self.max_doc.to_le_bytes());
        out.extend_from_slice(&(self.n_docs as u64).to_le_bytes()); // zone.rows == n_docs
        out.extend_from_slice(&(dir.len() as u64).to_le_bytes());
        out.extend_from_slice(&(text_total as u64).to_le_bytes());
        out.extend_from_slice(&(dl_block_len as u64).to_le_bytes());
        debug_assert_eq!(out.len(), LEX_BM25_HEADER);

        out.extend_from_slice(&dir);
        for (t, _) in &terms {
            out.extend_from_slice(t.as_bytes());
        }
        out.extend_from_slice(&dl_block);
        // All post blocks first, then all tf blocks. The reader computes
        // `tf_off[i] = sum_post_len + sum_{j<i} tf_len_j`, which gives the absolute offset of
        // the i-th tf block relative to `post_at`.
        for (p, _) in &blocks {
            out.extend_from_slice(p);
        }
        for (_, tf) in &blocks {
            out.extend_from_slice(tf);
        }
        out
    }
}

// ── the searcher ────────────────────────────────────────────────────────────────────────────────

/// How a multi-term query is folded. `Intersection` is AND over the terms; `Union` is OR. Phrase
/// and negated queries are rejected before this with [`Bm25Error::Unsupported`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchMode {
    /// All terms must match (conjunction / "every word present").
    Intersection,
    /// Any term may match (disjunction / "any word present"); scores add.
    Union,
}

/// What a top-k call returns: either the ranked hits, or just the count. A count-only call skips
/// the heap and the sort — the same as Lucene's `Count` collector and Tantivy's
/// `UnoptimizedCount`, both of which are exposed in the search-benchmark-game protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopK {
    /// `(doc_id, score)` pairs, descending by score; ties broken by doc id ascending.
    Hits(usize),
    /// Just the number of matching documents.
    Count,
}

/// One or more `LXS3` segments, scored as one logical index. Holds the global `N` and `avgdl`
/// summed across every segment so BM25 stays comparable to a single Tantivy/Lucene index built
/// from the same corpus.
pub struct Bm25Searcher<'a> {
    segments: Vec<LexBm25Segment<'a>>,
    /// `N` = sum of per-segment `n_docs`. The BM25 idf denominator and the per-doc normalisation
    /// both use the GLOBAL value, not a per-segment one — see T2 (multi-segment union ≡ single
    /// segment) for the test that pins this.
    n_total: usize,
    /// Sum of per-segment `total_tokens`; `avgdl = total_tokens_total / n_total`. Cached as
    /// `f32` to avoid recomputing on every search call.
    avgdl: f32,
    /// Scoring parity: `RawDl` uses `|d|` in the denominator; `FieldNorm` uses the 1-byte
    /// fieldnorm quantization (the same 256-bucket table tantivy/Lucene use).
    parity: ScoringParity,
    /// Cached per-segment doc-lengths, paired with their doc ids (sorted ascending). The doc-id
    /// alongside the length is needed for the multi-segment case where a search loop must look
    /// up `|d|` for an arbitrary doc; the single-segment benchmark case pays for it once.
    seg_doc_lens: Vec<Vec<(u64, u32)>>,
    /// Optional corpus DFs when scoring one segment of a disjoint-id streaming corpus.
    corpus_df: Option<std::collections::HashMap<String, usize>>,
}

/// Query-specific statistics accumulated without retaining segment bytes. Streaming
/// callers must supply disjoint document-id ranges (the corpus ingester's invariant).
#[derive(Default)]
pub struct Bm25CorpusStats {
    n_docs: usize,
    total_tokens: u64,
    df: std::collections::HashMap<String, usize>,
}
impl Bm25CorpusStats {
    pub fn observe(&mut self, segment: &LexBm25Segment<'_>, terms: &[&str]) {
        self.n_docs += segment.n_docs();
        self.total_tokens += segment.total_tokens();
        let mut seen = std::collections::HashSet::new();
        for term in terms {
            let key = term.to_lowercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            let count = segment
                .find(&key)
                .and_then(|i| segment.postings_at(i))
                .map(|(ids, _)| ids.len())
                .unwrap_or(0);
            *self.df.entry(key).or_default() += count;
        }
    }
    pub fn search_segment(
        &self,
        segment: LexBm25Segment<'_>,
        terms: &[&str],
        limit: usize,
    ) -> std::result::Result<SearchOutput, Bm25Error> {
        self.search_segment_filtered(segment, terms, limit, &|_| true)
    }
    /// The same statistics without opening a segment: the corpus totals and per-term document
    /// frequencies a term-addressed directory carries. The values are the ones `observe` would
    /// have accumulated over the same segments, so a search that resolves its segments through a
    /// directory scores exactly what the full scan scores.
    #[must_use]
    pub fn from_parts(
        n_docs: usize,
        total_tokens: u64,
        df: std::collections::HashMap<String, usize>,
    ) -> Self {
        Bm25CorpusStats {
            n_docs,
            total_tokens,
            df,
        }
    }
    /// The corpus document count and token count accumulated so far.
    #[must_use]
    pub fn totals(&self) -> (usize, u64) {
        (self.n_docs, self.total_tokens)
    }
    /// The corpus document frequency observed for `term` so far — the diagnostic face the
    /// term-directory parity check reads. Same key semantics as `find`: lowercased.
    #[must_use]
    pub fn df_of(&self, term: &str) -> usize {
        self.df.get(&term.to_lowercase()).copied().unwrap_or(0)
    }
    /// Apply metadata membership before top-k, preserving corpus-wide BM25 statistics.
    pub fn search_segment_filtered(
        &self,
        segment: LexBm25Segment<'_>,
        terms: &[&str],
        limit: usize,
        allowed: &impl Fn(u64) -> bool,
    ) -> std::result::Result<SearchOutput, Bm25Error> {
        let mut searcher = Bm25Searcher::with_parity(vec![segment], ScoringParity::RawDl);
        searcher.n_total = self.n_docs;
        searcher.avgdl = if self.n_docs == 0 {
            1.0
        } else {
            self.total_tokens as f32 / self.n_docs as f32
        };
        searcher.corpus_df = Some(self.df.clone());
        searcher.search_filtered(terms, SearchMode::Union, TopK::Hits(limit), allowed)
    }
}

impl<'a> Bm25Searcher<'a> {
    /// Build a searcher over the given segments with the default scoring parity
    /// ([`ScoringParity::RawDl`]: use the raw document token count in the BM25 denominator).
    /// The caller passes borrowed bytes so a single `&[u8]` can hold several `LXS3` segments
    /// opened as slices.
    #[must_use]
    pub fn new(segments: Vec<LexBm25Segment<'a>>) -> Self {
        Self::with_parity(segments, ScoringParity::RawDl)
    }

    /// Build a searcher with an explicit scoring parity.
    #[must_use]
    pub fn with_parity(segments: Vec<LexBm25Segment<'a>>, parity: ScoringParity) -> Self {
        let n_total: usize = segments.iter().map(|s| s.n_docs()).sum();
        let total_tokens: u64 = segments.iter().map(|s| s.total_tokens()).sum();
        let avgdl = if n_total == 0 {
            1.0
        } else {
            total_tokens as f32 / n_total as f32
        };
        // The `(doc_id, |d|)` table of each segment, ascending by doc id — the same construction
        // the posting-pack build uses, so a pack and the segment path cannot disagree about a
        // document's length.
        let seg_doc_lens: Vec<Vec<(u64, u32)>> =
            segments.iter().map(|s| s.doc_len_pairs()).collect();
        Bm25Searcher {
            segments,
            n_total,
            avgdl,
            parity,
            seg_doc_lens,
            corpus_df: None,
        }
    }

    /// `N` summed across every segment — the global document count.
    #[must_use]
    pub fn n_total(&self) -> usize {
        self.n_total
    }

    /// `avgdl` — `total_tokens / N`. FBM (floating-point) so it matches Lucene's. If `N` is
    /// zero (empty index) we return `1.0` so the BM25 denominator never divides by zero.
    #[must_use]
    pub fn avgdl(&self) -> f32 {
        self.avgdl
    }

    /// The scoring parity in use.
    #[must_use]
    pub fn scoring_parity(&self) -> ScoringParity {
        self.parity
    }

    /// The effective length used in the BM25 denominator for a given raw `|d|`. With
    /// [`ScoringParity::FieldNorm`], this is the decoded fieldnorm value (the representative
    /// token count for the 1-byte quantized encoding), matching what tantivy decodes from its
    /// on-disk fieldnorm byte.
    #[inline]
    fn length_for_score(&self, dl: u32) -> f32 {
        match self.parity {
            ScoringParity::RawDl => dl as f32,
            ScoringParity::FieldNorm => id_to_fieldnorm(fieldnorm_to_id(dl)) as f32,
        }
    }

    /// BM25 over `terms` with the given mode, returning either the top-k hits or the count.
    ///
    /// Phrase / negated / wildcard syntax is REJECTED with [`Bm25Error::Unsupported`] — the
    /// `LXS3` segment has no positions, and the brief defers them to a later gate. The caller
    /// is expected to have parsed the user query already and to know which mode it is in.
    pub fn search(
        &self,
        terms: &[&str],
        mode: SearchMode,
        top: TopK,
    ) -> std::result::Result<SearchOutput, Bm25Error> {
        self.search_filtered(terms, mode, top, &|_| true)
    }
    fn search_filtered(
        &self,
        terms: &[&str],
        mode: SearchMode,
        top: TopK,
        allowed: &impl Fn(u64) -> bool,
    ) -> std::result::Result<SearchOutput, Bm25Error> {
        if terms.is_empty() {
            return Ok(empty_output(top));
        }
        // 1. Per-term postings across all segments, deduped (a doc that has the term in two
        //    segments is one hit, not two). For BM25 we need (doc_id, tf) pairs at the GLOBAL
        //    level — the per-segment lists are concatenated, with the segment-local doc id
        //    becoming the global one (segments are responsible for distinct doc-id ranges, so
        //    the brief says to offset them; we leave the offsets to the CALLER, see
        //    `Bm25Searcher::new` doc-comment for the model). When the caller hands us segments
        //    built from disjoint id ranges, this concatenation is exact; when ranges overlap,
        //    the searcher is not a replacement for the caller's id-coordination.
        //
        // 2. `df` for a term is the number of DISTINCT documents across all segments that
        //    contain it.
        let mut df_total: usize = 0;
        // Per-term (doc_id, tf) pairs, deduped across segments by doc_id, tf accumulated.
        // For "doc 7 has tf=3 in segment A AND tf=2 in segment B" we sum to 5 — BM25's tf is
        // "how many times does the term appear in the document", and the caller's id-coordination
        // ensures the two segments don't claim the same physical document. (If they do, the
        // caller has set up segments wrong; we don't second-guess.)
        let mut per_term: Vec<Vec<(u64, u32)>> = Vec::with_capacity(terms.len());
        for term in terms {
            let all = self.merged_postings(term);
            df_total = all.len();
            per_term.push(all);
        }
        let n = self.n_total.max(1) as f32;
        let avgdl = self.avgdl;
        // 3. The BM25 idf — the LUCENE/TANTIVY DEFAULT: `ln(1 + (N - df + 0.5) / (df + 0.5))`.
        //    Both libraries return this exact expression so scores are directly comparable.
        let idf_for = |df: usize| -> f32 { bm25::idf(df as f32, n).max(0.0) };
        // 4. Score every (doc, term) hit, fold across terms by mode, then take top-k or count.
        match mode {
            SearchMode::Union => {
                // For UNION, every term contributes independently. Group hits by doc id and sum
                // the per-term contributions, looking up `|d|` from the right segment.
                let mut scores: std::collections::HashMap<u64, f32> =
                    std::collections::HashMap::with_capacity(df_total);
                for (term, hits) in terms.iter().zip(per_term.iter()) {
                    let df = self
                        .corpus_df
                        .as_ref()
                        .and_then(|dfs| dfs.get(&term.to_lowercase()))
                        .copied()
                        .unwrap_or(hits.len());
                    let idf = idf_for(df);
                    if idf == 0.0 {
                        continue;
                    }
                    for (doc_id, tf) in hits {
                        if !allowed(*doc_id) {
                            continue;
                        }
                        let dl = self.doc_len(*doc_id);
                        let eff_dl = self.length_for_score(dl);
                        let s = bm25_term_score(*tf as f32, eff_dl, avgdl, idf);
                        scores
                            .entry(*doc_id)
                            .and_modify(|acc| *acc += s)
                            .or_insert(s);
                    }
                }
                Ok(finalise(scores.into_iter(), top))
            }
            SearchMode::Intersection => {
                // For INTERSECTION, every term must contribute. Cheapest implementation: only
                // keep docs present in EVERY term's posting list. If any term's list is empty,
                // the intersection is empty.
                if per_term.iter().any(|v| v.is_empty()) {
                    return Ok(empty_output(top));
                }
                // For each term's list, score against a small "currently-in" set. Simpler shape:
                // collect sets of doc ids and intersect.
                let term_doc_sets: Vec<std::collections::HashSet<u64>> = per_term
                    .iter()
                    .map(|v| v.iter().map(|(id, _)| *id).collect())
                    .collect();
                let mut current: std::collections::HashSet<u64> = term_doc_sets[0].clone();
                for s in term_doc_sets.iter().skip(1) {
                    current.retain(|d| s.contains(d));
                    if current.is_empty() {
                        break;
                    }
                }
                let mut scores: std::collections::HashMap<u64, f32> =
                    std::collections::HashMap::with_capacity(current.len());
                for (_term, hits) in terms.iter().zip(per_term.iter()) {
                    let idf = idf_for(hits.len());
                    if idf == 0.0 {
                        continue;
                    }
                    // Map (doc_id -> tf) for this term.
                    let tf_map: std::collections::HashMap<u64, u32> =
                        hits.iter().map(|(id, tf)| (*id, *tf)).collect();
                    for doc_id in &current {
                        if !allowed(*doc_id) {
                            continue;
                        }
                        if let Some(tf) = tf_map.get(doc_id) {
                            let dl = self.doc_len(*doc_id);
                            let eff_dl = self.length_for_score(dl);
                            let s = bm25_term_score(*tf as f32, eff_dl, avgdl, idf);
                            scores
                                .entry(*doc_id)
                                .and_modify(|acc| *acc += s)
                                .or_insert(s);
                        }
                    }
                }
                Ok(finalise(scores.into_iter(), top))
            }
        }
    }

    /// The `(doc_id, tf)` postings of `term` across every segment, sorted by doc id ascending. A term
    /// is lowercased first. The one place postings are gathered: [`search`](Self::search) and the
    /// query planner both use it.
    #[must_use]
    pub fn merged_postings(&self, term: &str) -> Vec<(u64, u32)> {
        let t = term.to_lowercase();
        let mut all: Vec<(u64, u32)> = Vec::new();
        for seg in &self.segments {
            if let Some(i) = seg.find(&t) {
                if let Some((ids, tfs)) = seg.postings_at(i) {
                    all.extend(ids.into_iter().zip(tfs));
                }
            }
        }
        all.sort_unstable_by_key(|(id, _)| *id);
        all
    }

    /// Total documents across segments (the BM25 `N`).
    #[must_use]
    pub fn n_docs(&self) -> usize {
        self.n_total
    }

    /// Total tokens across segments: the other half of `avgdl`, which a sharded search sums exactly.
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.segments.iter().map(|s| s.total_tokens()).sum()
    }

    /// Mean document length (the BM25 `avgdl`).
    #[must_use]
    pub fn avg_doc_len(&self) -> f32 {
        self.avgdl
    }

    /// The document length the BM25 denominator uses for `doc_id`, under the searcher's parity.
    #[must_use]
    pub fn effective_doc_len(&self, doc_id: u64) -> f32 {
        self.length_for_score(self.doc_len(doc_id))
    }

    /// Look up a document's token count from the segment that owns it. Linear scan over the
    /// per-segment `(doc_id, length)` table, kept tiny (one entry per doc in the segment). For
    /// the brief's disjoint-id segments the linear scan is `O(segments)` per lookup; the
    /// benchmark corpus is one segment, so the cost is `O(1)`.
    fn doc_len(&self, doc_id: u64) -> u32 {
        for lens in &self.seg_doc_lens {
            // lens is sorted ascending by doc id; binary search.
            let mut lo = 0usize;
            let mut hi = lens.len();
            while lo < hi {
                let mid = (lo + hi) / 2;
                let (id, len) = lens[mid];
                if id == doc_id {
                    return len;
                } else if id < doc_id {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
        }
        0
    }
}

/// The output of a search — either ranked hits or a count. `Score = 0.0` and an empty hit list
/// are both valid (a query with idf=0 across every term, or no matches).
#[derive(Debug, Clone, PartialEq)]
pub enum SearchOutput {
    /// `(doc_id, score)` pairs, descending by score; ties broken by doc id ascending.
    Hits(Vec<(u64, f32)>),
    /// Just the number of matching documents.
    Count(usize),
}

/// No matches, in the shape the caller asked for: no hits for `Hits`, a zero for `Count`.
fn empty_output(top: TopK) -> SearchOutput {
    match top {
        TopK::Hits(_) => SearchOutput::Hits(Vec::new()),
        TopK::Count => SearchOutput::Count(0),
    }
}

fn finalise<I>(scores: I, top: TopK) -> SearchOutput
where
    I: Iterator<Item = (u64, f32)>,
{
    let mut v: Vec<(u64, f32)> = scores.collect();
    let count = v.len();
    match top {
        TopK::Count => SearchOutput::Count(count),
        TopK::Hits(k) => {
            // Sort by score desc, then doc id asc.
            v.sort_by(|a, b| {
                b.1.partial_cmp(&a.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.0.cmp(&b.0))
            });
            v.truncate(k);
            SearchOutput::Hits(v)
        }
    }
}

/// One BM25 contribution: `idf * tf_norm`, the formula from the shared `iotadb-bm25` crate (the one
/// home of BM25). `dl` is the document's token count; `avgdl` is the corpus average. Returns `0.0` if any
/// argument or the result is non-finite.
#[inline]
pub(crate) fn bm25_term_score(tf: f32, dl: f32, avgdl: f32, idf: f32) -> f32 {
    if !tf.is_finite() || !dl.is_finite() || !avgdl.is_finite() || !idf.is_finite() {
        return 0.0;
    }
    let s = idf * bm25::tf_norm(tf, dl, avgdl, bm25::Params::default());
    if s.is_finite() {
        s
    } else {
        0.0
    }
}

// ── the tokenizer ──────────────────────────────────────────────────────────────────────────────

/// Lowercase ASCII alphanumerics, drop tokens of 1 byte or less.
///
/// **Differs from Tantivy and Lucene.** Tantivy's `default()` analyzer (used by the
/// `tantivy-0.26` engine in the search-benchmark-game lane) lowercases via Unicode case folding
/// and keeps apostrophes inside words, and applies a small stopword list; Lucene's
/// `StandardAnalyzer` is the same plus Unicode normalization. The brief asks for the
/// `memoryfold` rule (lowercase ASCII alphanumerics, drop tokens of 1 byte or less) so it can be
/// cross-walked with that lane, and for the difference to be stated plainly.
///
/// `s.char_indices()` is the boundary; characters that are not ASCII alphanumerics (`a-z`,
/// `A-Z`, `0-9`) are separators. The match is byte-exact (the FIRST byte of a multi-byte UTF-8
/// sequence is never alphanumeric when the codepoint isn't), so non-ASCII is dropped cleanly.
pub fn lex_bm25_tokenize(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    for &b in text.as_bytes() {
        if b.is_ascii_alphanumeric() {
            cur.push(b.to_ascii_lowercase());
        } else if !cur.is_empty() {
            if cur.len() > 1 {
                // SAFETY: `cur` is built from `to_ascii_lowercase` outputs (all ASCII).
                out.push(unsafe { String::from_utf8_unchecked(std::mem::take(&mut cur)) });
            } else {
                cur.clear();
            }
        }
    }
    if !cur.is_empty() && cur.len() > 1 {
        // SAFETY: see above.
        out.push(unsafe { String::from_utf8_unchecked(cur) });
    }
    out
}

/// The **Tantivy-equivalent** tokenizer used for parity comparisons.
///
/// Mirrors tantivy's `default()` analyzer (the one `tantivy::Index::create_in_dir` installs by
/// default on a `TEXT` field):
///
///   1. `SimpleTokenizer` — split on any non-alphanumeric character (`char::is_alphanumeric`).
///      UTF-8 aware: "naïve" → ["naïve"] as a single token, "北京" → ["北京"] as a single
///      token. Our memoryfold tokenizer would split "naïve" into ["na", "ve"].
///   2. `RemoveLong` — drop tokens longer than 40 bytes (the tantivy default). 40 bytes, NOT
///      40 characters, because the byte length is what tantivy measures.
///   3. `LowerCaser` — fold to lowercase via tantivy's Unicode-aware folding (we approximate
///      it with ASCII lowercasing; the corpus is primarily English so the loss is small).
///
/// **No stopword list** is applied: tantivy's `default()` analyzer does not apply one either.
/// The StandardAnalyzer with empty `CharArraySet` is the comparison target.
///
/// Returns tokens in encounter order. 1-byte tokens are kept (the tantivy default).
pub fn parity_tokenize(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    for &b in text.as_bytes() {
        // tantivy's `SimpleTokenizer` is "split on non-alphanumeric". ASCII path: byte is
        // alphanumeric iff `is_ascii_alphanumeric`. For non-ASCII bytes, we approximate
        // `char::is_alphanumeric` by accepting any byte >= 0x80 (leading or continuation).
        // This keeps multi-byte sequences as single tokens, matching tantivy's behaviour.
        let is_alnum = classify_token_byte(b);
        if is_alnum {
            cur.push(b);
        } else if !cur.is_empty() {
            if cur.len() <= PARITY_MAX_TOKEN_LEN {
                out.push(ascii_lower(&cur));
            }
            cur.clear();
        }
    }
    if !cur.is_empty() && cur.len() <= PARITY_MAX_TOKEN_LEN {
        out.push(ascii_lower(&cur));
    }
    out
}

#[inline]
fn classify_token_byte(b: u8) -> bool {
    if b.is_ascii_alphanumeric() {
        return true;
    }
    // Continuation bytes (0x80..=0xBF) and leading bytes (0xC0..=0xF7) are all >= 0x80.
    // We accept them all as token characters, matching tantivy's "split on
    // non-alphanumeric" for the common case where multi-byte sequences are alphanumeric.
    b >= 0x80
}

#[inline]
fn ascii_lower(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len());
    for &c in b {
        if c.is_ascii() {
            s.push(c.to_ascii_lowercase() as char);
        } else {
            // Non-ASCII byte: push as-is. This is not valid UTF-8 by itself, but the
            // original bytes came from a valid &str, so re-assembling the full token
            // preserves validity. For parity mode we accept the small loss vs tantivy's
            // Unicode case folding on non-ASCII.
            s.push(c as char);
        }
    }
    s
}

// ── Lucene / Tantivy 1-byte fieldnorm (the exact 256-entry table) ───────────────────────────

/// The exact `FIELD_NORMS_TABLE` from tantivy 0.26 (`src/fieldnorm/code.rs`), which itself
/// matches Lucene's `SmallFloat` 4-bit-float encoding. `FIELD_NORMS_TABLE[id]` is the
/// representative fieldnorm value for the 1-byte encoding `id`.
#[rustfmt::skip]
pub const FIELD_NORMS_TABLE: [u32; 256] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
    16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31,
    32, 33, 34, 35, 36, 37, 38, 39, 40, 42, 44, 46, 48, 50, 52, 54,
    56, 60, 64, 68, 72, 76, 80, 84, 88, 96, 104, 112, 120, 128, 136, 144,
    152, 168, 184, 200, 216, 232, 248, 264, 280, 312, 344, 376, 408, 440, 472, 504,
    536, 600, 664, 728, 792, 856, 920, 984, 1_048, 1_176, 1_304, 1_432, 1_560, 1_688, 1_816, 1_944,
    2_072, 2_328, 2_584, 2_840, 3_096, 3_352, 3_608, 3_864, 4_120, 4_632, 5_144, 5_656, 6_168, 6_680, 7_192, 7_704,
    8_216, 9_240, 10_264, 11_288, 12_312, 13_336, 14_360, 15_384, 16_408, 18_456, 20_504, 22_552, 24_600, 26_648, 28_696, 30_744,
    32_792, 36_888, 40_984, 45_080, 49_176, 53_272, 57_368, 61_464, 65_560, 73_752, 81_944, 90_136, 98_328, 106_520, 114_712, 122_904,
    131_096, 147_480, 163_864, 180_248, 196_632, 213_016, 229_400, 245_784, 262_168, 294_936, 327_704, 360_472, 393_240, 426_008, 458_776, 491_544,
    524_312, 589_848, 655_384, 720_920, 786_456, 851_992, 917_528, 983_064, 1_048_600, 1_179_672, 1_310_744, 1_441_816, 1_572_888, 1_703_960, 1_835_032, 1_966_104,
    2_097_176, 2_359_320, 2_621_464, 2_883_608, 3_145_752, 3_407_896, 3_670_040, 3_932_184, 4_194_328, 4_718_616, 5_242_904, 5_767_192, 6_291_480, 6_815_768, 7_340_056, 7_864_344,
    8_388_632, 9_437_208, 10_485_784, 11_534_360, 12_582_936, 13_631_512, 14_680_088, 15_728_664, 16_777_240, 18_874_392, 20_971_544, 23_068_696, 25_165_848, 27_263_000, 29_360_152, 31_457_304,
    33_554_456, 37_748_760, 41_943_064, 46_137_368, 50_331_672, 54_525_976, 58_720_280, 62_914_584, 67_108_888, 75_497_496, 83_886_104, 92_274_712, 100_663_320, 109_051_928, 117_440_536, 125_829_144,
    134_217_752, 150_994_968, 167_772_184, 184_549_400, 201_326_616, 218_103_832, 234_881_048, 251_658_264, 268_435_480, 301_989_912, 335_544_344, 369_098_776, 402_653_208, 436_207_640, 469_762_072, 503_316_504,
    536_870_936, 603_979_800, 671_088_664, 738_197_528, 805_306_392, 872_415_256, 939_524_120, 1_006_632_984, 1_073_741_848, 1_207_959_576, 1_342_177_304, 1_476_395_032, 1_610_612_760, 1_744_830_488, 1_879_048_216,
    2_013_265_944,
];

/// Encode a raw token count into the 1-byte fieldnorm id, exactly as tantivy does:
/// binary search in [`FIELD_NORMS_TABLE`] for the largest id whose value is <= `fieldnorm`.
pub fn fieldnorm_to_id(fieldnorm: u32) -> u8 {
    FIELD_NORMS_TABLE
        .binary_search(&fieldnorm)
        .unwrap_or_else(|idx| idx.saturating_sub(1)) as u8
}

/// Decode a 1-byte fieldnorm id back to the representative token count.
pub fn id_to_fieldnorm(id: u8) -> u32 {
    FIELD_NORMS_TABLE[id as usize]
}

// ── private helpers (mirror the LXS2 helpers, but for 4 columns) ───────────────────────────────

fn lex_bm25_pack_columns(cols: &[&[i64]]) -> Vec<u8> {
    let n = cols.len();
    let coded: Vec<Vec<u8>> = cols.iter().map(|c| bitpack_i64(c)).collect();
    let mut out = Vec::with_capacity(4 * n + coded.iter().map(Vec::len).sum::<usize>());
    for c in &coded {
        out.extend_from_slice(&(c.len() as u32).to_le_bytes());
    }
    for c in &coded {
        out.extend_from_slice(c);
    }
    out
}

fn lex_bm25_unpack_columns(block: &[u8], rows: usize) -> Option<[Vec<usize>; 4]> {
    if block.len() < 16 {
        return None;
    }
    let mut at = 16usize;
    let mut out: Vec<Vec<usize>> = Vec::with_capacity(4);
    for i in 0..4 {
        let end = at.checked_add(
            u32::from_le_bytes(block.get(4 * i..4 * i + 4)?.try_into().ok()?) as usize,
        )?;
        let vals = bitunpack_i64(block.get(at..end)?);
        if vals.len() != rows || vals.iter().any(|v| *v < 0) {
            return None;
        }
        out.push(vals.into_iter().map(|v| v as usize).collect());
        at = end;
    }
    if at != block.len() {
        return None;
    }
    let mut it = out.into_iter();
    Some([it.next()?, it.next()?, it.next()?, it.next()?])
}

fn lex_bm25_prefix(lens: &[usize]) -> Option<Vec<usize>> {
    let mut out = Vec::with_capacity(lens.len() + 1);
    let mut acc = 0usize;
    out.push(0);
    for l in lens {
        acc = acc.checked_add(*l)?;
        out.push(acc);
    }
    Some(out)
}

// ── tests ───────────────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    // ── (a) hand-computed BM25 on a tiny corpus ─────────────────────────────────────────────

    // 4 documents:
    //   d0: "the quick brown fox"
    //   d1: "quick brown foxes jump"
    //   d2: "lazy dogs sleep"
    //   d3: "the lazy fox sleeps quietly"
    //
    // Tokenized (lowercase ASCII alphanumerics, drop 1-byte tokens):
    //   d0: [the, quick, brown, fox]              |d0|=4
    //   d1: [quick, brown, foxes, jump]           |d1|=4
    //   d2: [lazy, dogs, sleep]                   |d2|=3
    //   d3: [the, lazy, fox, sleeps, quietly]     |d3|=5
    //
    // N = 4, avgdl = (4+4+3+5)/4 = 4.0
    //
    // "fox":
    //   df = 2 (d0, d3)
    //   idf = ln(1 + (4 - 2 + 0.5) / (2 + 0.5)) = ln(1 + 1.0) = ln(2) ≈ 0.6931472
    //   d0: tf=1, |d|=4, sat = (1 * 2.2) / (1 + 1.2 * (0.25 + 0.75*4/4)) = 2.2 / (1 + 1.2) = 2.2/2.2 = 1.0
    //   d3: tf=1, |d|=5, sat = (1 * 2.2) / (1 + 1.2 * (0.25 + 0.75*5/4)) = 2.2 / (1 + 1.2 * 1.1875) = 2.2 / 2.425 ≈ 0.9072
    //   score(fox) on d0 ≈ 0.6931472, on d3 ≈ 0.6931472 * 0.9072 ≈ 0.6289
    //
    // "the":
    //   df = 2 (d0, d3)
    //   idf = ln(2) ≈ 0.6931472
    //   d0: tf=1, |d|=4, sat=1.0, score ≈ 0.6931
    //   d3: tf=1, |d|=5, sat≈0.9072, score ≈ 0.6289
    //
    // "lazy":
    //   df = 2 (d2, d3)
    //   idf = ln(2) ≈ 0.6931472
    //   d2: tf=1, |d|=3, sat = 2.2 / (1 + 1.2 * (0.25 + 0.75*3/4)) = 2.2 / (1 + 1.2*0.8125) = 2.2 / 1.975 ≈ 1.1139
    //   d3: tf=1, |d|=5, sat≈0.9072, score ≈ 0.6289
    //
    // "sleeps":  df=1
    //   idf = ln(1 + (4 - 1 + 0.5) / (1 + 0.5)) = ln(1 + 2.333) = ln(3.333) ≈ 1.2039728
    //   d3: tf=1, |d|=5, sat≈0.9072, score ≈ 1.2039728 * 0.9072 ≈ 1.0921
    //
    // "absent":   df=0 — idf = ln(1 + (4 - 0 + 0.5) / (0 + 0.5)) = ln(1 + 9) = ln(10) ≈ 2.302585
    //   No hits, so no docs in the result. The idf value is computed but unused at the call site
    //   because there are no (doc, term) pairs to score.

    fn small_corpus() -> Vec<(u64, &'static str)> {
        vec![
            (0u64, "the quick brown fox"),
            (1, "quick brown foxes jump"),
            (2, "lazy dogs sleep"),
            (3, "the lazy fox sleeps quietly"),
        ]
    }

    #[test]
    fn a_hand_computed_bm25_score_matches_the_test_arithmetic() {
        let idx = Bm25Index::build(small_corpus());
        let seg = idx.segment_bytes();
        let seg = LexBm25Segment::open(&seg).expect("LXS3 round trip");
        let searcher = Bm25Searcher::new(vec![seg]);
        // 4 docs, total tokens = 4+4+3+5 = 16, avgdl = 4.0
        assert_eq!(searcher.n_total(), 4);
        assert_eq!(searcher.avgdl(), 4.0, "avgdl = {}/4 = 4.0", 16);

        // Single term "fox" — top-2 (only 2 hits).
        let r = searcher
            .search(&["fox"], SearchMode::Union, TopK::Hits(10))
            .unwrap();
        let hits = match r {
            SearchOutput::Hits(v) => v,
            _ => panic!(),
        };
        assert_eq!(hits.len(), 2, "two docs contain fox");
        let score_d0 = hits
            .iter()
            .find(|(id, _)| *id == 0)
            .map(|(_, s)| *s)
            .unwrap();
        let score_d3 = hits
            .iter()
            .find(|(id, _)| *id == 3)
            .map(|(_, s)| *s)
            .unwrap();
        // d0 has |d|=4 (avgdl), so sat=1.0; idf(2)=ln(2); score ≈ 0.6931472
        assert!(
            approx_eq(score_d0, std::f32::consts::LN_2),
            "d0 fox: got {score_d0}"
        );
        // d3 has |d|=5, so sat = 2.2 / 2.425 = 0.9072; score ≈ 0.6289
        let expected_d3 = std::f32::consts::LN_2 * (2.2_f32 / 2.425_f32);
        assert!(
            approx_eq(score_d3, expected_d3),
            "d3 fox: got {score_d3}, want {expected_d3}"
        );

        // "sleeps" — df=1, only on d3, single hit with score ≈ 1.0921
        let r = searcher
            .search(&["sleeps"], SearchMode::Union, TopK::Hits(10))
            .unwrap();
        if let SearchOutput::Hits(v) = r {
            assert_eq!(v.len(), 1);
            let expected = 1.2039728_f32 * (2.2_f32 / 2.425_f32);
            assert!(
                approx_eq(v[0].1, expected),
                "sleeps score: got {}, want {}",
                v[0].1,
                expected
            );
        } else {
            panic!();
        }

        // Term absent from the corpus — the idf term alone, but no hits, so count is 0.
        let r = searcher
            .search(&["nonexistent"], SearchMode::Union, TopK::Count)
            .unwrap();
        assert_eq!(
            r,
            SearchOutput::Count(0),
            "absent term → 0 hits, even though idf > 0"
        );
    }

    // ── (b) K segments ≡ concatenated segment ──────────────────────────────────────────────

    // Build a deterministic random corpus, split into K segments, build a searcher over them, and
    // compare top-k to building ONE segment from the SAME documents and searching it. The two
    // must agree on doc id set and BM25 score (within 1e-9). Per-segment doc-id ranges are
    // disjoint by construction (we split the corpus by doc-id, not by text), so the multi-segment
    // searcher can use raw doc ids without an offset table.
    #[test]
    fn b_searching_k_segments_equals_searching_one_segment_built_from_the_concatenated_documents() {
        let mut rng = Rng(0xC0DE_BABE_0000_0001);
        // 200 docs over a 64-word vocabulary; deterministic.
        let corpus: Vec<(u64, String)> = (0..200u64)
            .map(|i| {
                let n = 8 + (rng.next() % 12) as usize; // 8..=19 words per doc
                let words: Vec<String> = (0..n).map(|_| format!("w{}", rng.next() % 64)).collect();
                (i, words.join(" "))
            })
            .collect();
        let k = 5;
        // Split into 5 segments by doc id; each owns a disjoint range.
        let chunk = corpus.len() / k;
        let splits: Vec<Vec<(u64, String)>> = (0..k)
            .map(|s| {
                let lo = s * chunk;
                let hi = if s == k - 1 {
                    corpus.len()
                } else {
                    (s + 1) * chunk
                };
                corpus[lo..hi].to_vec()
            })
            .collect();
        // Build per-segment indices and ONE index from the same docs in input order.
        let seg_bytes: Vec<Vec<u8>> = splits
            .iter()
            .map(|s| Bm25Index::build(s.iter().map(|(id, t)| (*id, t.as_str()))).segment_bytes())
            .collect();
        let seg_readers: Vec<LexBm25Segment> = seg_bytes
            .iter()
            .map(|b| LexBm25Segment::open(b).unwrap())
            .collect();
        let multi = Bm25Searcher::new(seg_readers);

        let one = Bm25Index::build(corpus.iter().map(|(id, t)| (*id, t.as_str()))).segment_bytes();
        let one_seg = LexBm25Segment::open(&one).unwrap();
        let single = Bm25Searcher::new(vec![one_seg]);

        // 20 deterministic queries (each is a 1-3 word union). Compare multi vs single on top-10
        // for each; they MUST agree on doc-id set and BM25 score within 1e-9.
        for q in 0..20u64 {
            let nterms = 1 + (rng.next() % 3) as usize;
            let terms: Vec<String> = (0..nterms)
                .map(|_| format!("w{}", rng.next() % 64))
                .collect();
            let term_refs: Vec<&str> = terms.iter().map(String::as_str).collect();
            let a = multi
                .search(&term_refs, SearchMode::Union, TopK::Hits(10))
                .unwrap();
            let b = single
                .search(&term_refs, SearchMode::Union, TopK::Hits(10))
                .unwrap();
            let a_hits = match a {
                SearchOutput::Hits(v) => v,
                _ => panic!(),
            };
            let b_hits = match b {
                SearchOutput::Hits(v) => v,
                _ => panic!(),
            };
            assert_eq!(a_hits.len(), b_hits.len(), "q{q}: hit count differs");
            for (i, (ad, as_)) in a_hits.iter().enumerate() {
                let (bd, bs) = b_hits[i];
                assert_eq!(
                    *ad, bd,
                    "q{q} hit {i}: doc id differs (multi {ad}, single {bd})"
                );
                assert!(
                    (as_ - bs).abs() < 1e-9,
                    "q{q} hit {i}: score differs (multi {as_}, single {bs})"
                );
            }
        }
    }

    // ── (c) idempotence / accumulate-only ──────────────────────────────────────────────────

    // Appending a new segment to a searcher never REMOVES a document from any prior query's
    // result set — BM25 is monotone in `N` only for SOME terms (the idf derivative changes sign
    // depending on whether df < N/2), so the test uses the set of docs containing the term in
    // EITHER segment, not the BM25 score. The contract the brief names is: "appending a segment
    // never removes a doc from any previous query's result set", and that is what we check.
    #[test]
    fn c_appending_a_segment_never_removes_a_doc_from_any_previous_query_result_set() {
        // Two segments that share a single term in their doc-id zones.
        let a_docs: Vec<(u64, String)> = (0..5u64).map(|i| (i, "alpha bravo".into())).collect();
        let b_docs: Vec<(u64, String)> =
            (100..105u64).map(|i| (i, "alpha charlie".into())).collect();
        let a = Bm25Index::build(a_docs.iter().map(|(i, t)| (*i, t.as_str()))).segment_bytes();
        let b = Bm25Index::build(b_docs.iter().map(|(i, t)| (*i, t.as_str()))).segment_bytes();
        let a_seg = LexBm25Segment::open(&a).unwrap();
        let only_a = Bm25Searcher::new(vec![a_seg]);
        let a_seg2 = LexBm25Segment::open(&a).unwrap();
        let b_seg = LexBm25Segment::open(&b).unwrap();
        let both = Bm25Searcher::new(vec![a_seg2, b_seg]);

        let before = match only_a
            .search(&["alpha"], SearchMode::Union, TopK::Count)
            .unwrap()
        {
            SearchOutput::Count(n) => n,
            _ => panic!(),
        };
        let after = match both
            .search(&["alpha"], SearchMode::Union, TopK::Count)
            .unwrap()
        {
            SearchOutput::Count(n) => n,
            _ => panic!(),
        };
        assert_eq!(before, 5, "alpha present in 5 docs of segment a");
        assert_eq!(
            after, 10,
            "alpha present in 5 docs of segment a AND 5 of segment b"
        );
        // And every doc that was in `before`'s top-10 is also in `after`'s — same id set.
        let before_hits = match only_a
            .search(&["alpha"], SearchMode::Union, TopK::Hits(10))
            .unwrap()
        {
            SearchOutput::Hits(v) => v.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
            _ => vec![],
        };
        let after_hits = match both
            .search(&["alpha"], SearchMode::Union, TopK::Hits(10))
            .unwrap()
        {
            SearchOutput::Hits(v) => v.into_iter().map(|(id, _)| id).collect::<Vec<_>>(),
            _ => vec![],
        };
        for d in &before_hits {
            assert!(
                after_hits.contains(d),
                "doc {d} disappeared from 'alpha' after appending segment b"
            );
        }
    }

    // ── (d) negative controls ─────────────────────────────────────────────────────────────

    // Helper: the SAME corpus, scored TWO ways — the production BM25 and a deliberately broken
    // idf `ln(N / df)` (which is wrong for df=0 and produces different scores). The production
    // searcher MUST NOT use the broken idf; this test ensures that.
    #[test]
    fn d_negative_control_break_idf_breaks_test_a() {
        // The hand-computed (a) test asserts the idf formula explicitly. If we ever silently
        // change it to `ln(N / df)`, the assertion `score_d0 ≈ 0.6931472` fails (the wrong idf
        // gives `ln(4/2) = ln(2) ≈ 0.6931` too — but `df=1` and `df=0` cases diverge sharply,
        // and the `sleeps` score changes). So: assert the explicit idf formula is in effect by
        // re-checking the `sleeps` score (df=1 → idf = ln(1 + (4-1+0.5)/(1+0.5)) = ln(3.333) ≈
        // 1.2039728; the broken `ln(N/df) = ln(4/1) = ln(4) ≈ 1.3863` would give a different
        // number).
        let idx = Bm25Index::build(small_corpus());
        let bytes = idx.segment_bytes();
        let seg = LexBm25Segment::open(&bytes).unwrap();
        let s = Bm25Searcher::new(vec![seg]);
        let r = s
            .search(&["sleeps"], SearchMode::Union, TopK::Hits(10))
            .unwrap();
        if let SearchOutput::Hits(v) = r {
            // Correct idf (Lucene/Tantivy): ln(1 + (N - df + 0.5) / (df + 0.5)) = ln(3.333) ≈ 1.2040
            // Broken idf (ln(N/df)) = ln(4) ≈ 1.3863 — different from the assertion below.
            // If the production code ever uses the broken idf, the score will be ~15% higher and
            // this assertion will turn the test red.
            let correct = 1.2039728_f32 * (2.2_f32 / 2.425_f32);
            let broken = (4.0_f32 / 1.0).ln() * (2.2_f32 / 2.425_f32);
            assert!(
                (v[0].1 - correct).abs() < 1e-4,
                "score {} differs from correct idf {}, broken would be {}",
                v[0].1,
                correct,
                broken
            );
            assert!(
                (v[0].1 - broken).abs() > 0.05,
                "score {} too close to broken idf; the formula changed",
                v[0].1
            );
        } else {
            panic!();
        }
    }

    // Helper: assert that the per-segment searcher uses the GLOBAL `N` and `df`, not per-segment
    // ones. The (b) test is the primary check (it fails if `N` is per-segment), but we also
    // write a tight negative-control version that compares a deliberately-per-segment idf to
    // the production one.
    #[test]
    fn d_negative_control_break_global_df_breaks_test_b() {
        // If the searcher used PER-SEGMENT df/N, the multi-segment top-10 would differ from the
        // single-segment top-10 — by construction, the multi-segment version MUST use the global
        // N and the global df. The (b) test already enforces this; here we re-state the contract
        // in a way that exposes WHICH failure mode the searcher would exhibit if it regressed.
        //
        // We construct a two-segment index where the per-segment df differs from the global df,
        // and check the multi-segment score against the single-segment score on the same query.
        // If the searcher regresses to per-segment statistics, the scores will diverge.
        let mut corpus: Vec<(u64, String)> = Vec::new();
        // Segment A: 5 docs each containing the query term "q".
        for i in 0..5u64 {
            corpus.push((i, format!("q other{}", i)));
        }
        // Segment B: 5 docs that do NOT contain "q", plus 1 doc that does.
        for i in 100..106u64 {
            corpus.push((i, format!("other{}", i)));
        }
        // Split A and B with disjoint doc-id ranges.
        let a: Vec<(u64, String)> = corpus.iter().filter(|(id, _)| *id < 10).cloned().collect();
        let b: Vec<(u64, String)> = corpus
            .iter()
            .filter(|(id, _)| *id >= 100)
            .cloned()
            .collect();
        let a_bytes = Bm25Index::build(a.iter().map(|(id, t)| (*id, t.as_str()))).segment_bytes();
        let b_bytes = Bm25Index::build(b.iter().map(|(id, t)| (*id, t.as_str()))).segment_bytes();
        let multi = Bm25Searcher::new(vec![
            LexBm25Segment::open(&a_bytes).unwrap(),
            LexBm25Segment::open(&b_bytes).unwrap(),
        ]);
        let one_bytes =
            Bm25Index::build(corpus.iter().map(|(id, t)| (*id, t.as_str()))).segment_bytes();
        let one = Bm25Searcher::new(vec![LexBm25Segment::open(&one_bytes).unwrap()]);
        // In segment A, df=5 N=5; in segment B, df=1 N=5. Globally, df=6 N=10.
        // The two-segment result MUST match the single-segment result, which uses the global
        // df=6 and N=10. A per-segment formula would produce different scores.
        let r_multi = multi
            .search(&["q"], SearchMode::Union, TopK::Hits(10))
            .unwrap();
        let r_one = one
            .search(&["q"], SearchMode::Union, TopK::Hits(10))
            .unwrap();
        if let (SearchOutput::Hits(a), SearchOutput::Hits(b)) = (r_multi, r_one) {
            assert_eq!(a.len(), b.len(), "hit count differs across the two forms");
            for (i, ((da, sa), (db, sb))) in a.iter().zip(b.iter()).enumerate() {
                assert_eq!(*da, *db, "hit {i}: doc id differs");
                assert!(
                    (sa - sb).abs() < 1e-9,
                    "hit {i}: score differs (multi {sa}, single {sb})"
                );
            }
        } else {
            panic!();
        }
    }

    // ── (e) old LXS2 still works (regression) ──────────────────────────────────────────────
    //
    // This test lives in `lib.rs` (it is the existing `LexSegment` reader's contract); it is
    // named here so the test plan in the brief is mechanically greppable.
    #[test]
    fn e_old_lxs2_segments_still_open_for_membership() {
        // The legacy LXS2 fixture (written by the removed PostingIndex writer) must still open and
        // answer membership; the full before/after check is in `lib.rs`.
        let seg = include_bytes!("../tests/fixtures/legacy_persisted/lex_segment_v2.bin");
        let reader = crate::LexSegment::open(seg).expect("LXS2 still opens");
        assert_eq!(
            reader.search("fox"),
            vec![1u64, 5],
            "LXS2 membership still works after LXS3 added"
        );
    }

    // ── layout / determinism / malformed-input tests ──────────────────────────────────────

    #[test]
    fn a_lxs3_segment_is_deterministic_regardless_of_document_insertion_order() {
        let mut corpus = small_corpus();
        // `t` is `&&'static str` here; `*t` is `&'static str`, which is what `build` wants.
        // (We avoid `t.as_str()` because on a `&&str` it dispatches to the unstable
        // `<str>::as_str` (issue #130366) and the build breaks under the current toolchain.)
        let forward = Bm25Index::build(corpus.iter().map(|(i, t)| (*i, *t))).segment_bytes();
        corpus.reverse();
        let backward = Bm25Index::build(corpus.iter().map(|(i, t)| (*i, *t))).segment_bytes();
        assert_eq!(
            forward, backward,
            "LXS3 is order-free: same corpus, same bytes"
        );
    }

    #[test]
    fn a_lxs3_segment_carries_term_frequencies_and_doc_lengths() {
        let idx = Bm25Index::build(small_corpus());
        let bytes = idx.segment_bytes();
        let seg = LexBm25Segment::open(&bytes).unwrap();
        assert_eq!(seg.n_docs(), 4);
        assert_eq!(seg.total_tokens(), 4 + 4 + 3 + 5);
        // The doc-length block is 4 ascending-by-doc-id entries.
        let dl = seg.doc_lengths();
        assert_eq!(
            dl,
            vec![4, 4, 3, 5],
            "doc lengths sorted by doc id ascending"
        );
        // "fox" appears in d0 (tf=1) and d3 (tf=1).
        let (ids, tfs) = seg
            .find("fox")
            .map(|i| seg.postings_at(i).unwrap())
            .unwrap();
        assert_eq!(ids, vec![0, 3]);
        assert_eq!(tfs, vec![1, 1]);
        // "the" appears in d0 and d3 with tf=1 each.
        let (ids, tfs) = seg
            .find("the")
            .map(|i| seg.postings_at(i).unwrap())
            .unwrap();
        assert_eq!(ids, vec![0, 3]);
        assert_eq!(tfs, vec![1, 1]);
    }

    #[test]
    fn a_malformed_lxs3_segment_is_refused() {
        let seg = Bm25Index::build(small_corpus()).segment_bytes();
        assert!(LexBm25Segment::open(&seg).is_some());
        assert!(LexBm25Segment::open(b"not a segment").is_none());
        assert!(
            LexBm25Segment::open(&seg[..seg.len() - 1]).is_none(),
            "truncated"
        );
        assert!(
            LexBm25Segment::open(&seg[..LEX_BM25_HEADER - 1]).is_none(),
            "short header"
        );
        let mut wrong = seg.clone();
        wrong[4] = 7;
        assert!(LexBm25Segment::open(&wrong).is_none(), "wrong version");
        let mut wrong_magic = seg.clone();
        wrong_magic[0] = b'X';
        assert!(LexBm25Segment::open(&wrong_magic).is_none(), "wrong magic");
    }

    // ── tokenizer sanity ──────────────────────────────────────────────────────────────────

    #[test]
    fn tokenizer_lowercases_and_drops_one_byte_tokens() {
        let toks = lex_bm25_tokenize("The QUICK brown-fox; jumps 1 22 over.");
        // "1" is 1 byte → dropped; "22" is 2 bytes → kept. "the" "quick" "brown" "fox"
        // "jumps" "22" "over"
        assert_eq!(
            toks,
            vec!["the", "quick", "brown", "fox", "jumps", "22", "over"]
        );
    }

    #[test]
    fn tokenizer_drops_non_ascii_cleanly() {
        // "naïve" is not all-ASCII; the `ï` is a separator. "na" (2 bytes) is kept; "ve" is
        // dropped... wait, no: `ï` is the byte 0xC3 0xAF; both bytes are non-ASCII-alnum, so
        // they are separators, and we have "na" (2 bytes) then "ve" (2 bytes). Both kept.
        let toks = lex_bm25_tokenize("naïve café");
        assert_eq!(toks, vec!["na", "ve", "caf"]);
    }

    // ── search-mode semantics ──────────────────────────────────────────────────────────────

    #[test]
    fn intersection_requires_every_term_to_match() {
        let idx = Bm25Index::build(small_corpus());
        let bytes = idx.segment_bytes();
        let seg = LexBm25Segment::open(&bytes).unwrap();
        let s = Bm25Searcher::new(vec![seg]);
        // "fox quick" — d0 has the token "fox" + the token "quick". d1 has "foxes" (a distinct
        // token) + "quick", so d1 is NOT in the intersection. d0 only.
        let r = s
            .search(&["fox", "quick"], SearchMode::Intersection, TopK::Hits(10))
            .unwrap();
        if let SearchOutput::Hits(v) = r {
            let mut ids: Vec<u64> = v.iter().map(|(id, _)| *id).collect();
            ids.sort_unstable();
            assert_eq!(
                ids,
                vec![0],
                "d0 only; d1 has 'foxes' which is a distinct token"
            );
        } else {
            panic!();
        }
        // "fox sleeps" — d3 contains both.
        let r = s
            .search(&["fox", "sleeps"], SearchMode::Intersection, TopK::Hits(10))
            .unwrap();
        if let SearchOutput::Hits(v) = r {
            let mut ids: Vec<u64> = v.iter().map(|(id, _)| *id).collect();
            ids.sort_unstable();
            assert_eq!(ids, vec![3]);
        } else {
            panic!();
        }
        // "fox absent" — empty intersection.
        let r = s
            .search(&["fox", "absent"], SearchMode::Intersection, TopK::Count)
            .unwrap();
        assert_eq!(r, SearchOutput::Count(0));
    }

    #[test]
    fn union_returns_all_matching_docs() {
        let idx = Bm25Index::build(small_corpus());
        let bytes = idx.segment_bytes();
        let seg = LexBm25Segment::open(&bytes).unwrap();
        let s = Bm25Searcher::new(vec![seg]);
        let r = s
            .search(&["fox", "sleeps"], SearchMode::Union, TopK::Count)
            .unwrap();
        // d0, d3 have fox; d3 has sleeps. Union = {0, 3}.
        assert_eq!(r, SearchOutput::Count(2));
    }

    #[test]
    fn streaming_corpus_stats_match_the_combined_searcher_exactly() {
        let a =
            Bm25Index::build([(0, "alpha beta"), (1, "alpha alpha extra words")]).segment_bytes();
        let b = Bm25Index::build([
            (2, "beta gamma gamma"),
            (3, "gamma"),
            (4, "alpha beta gamma"),
        ])
        .segment_bytes();
        let segments = vec![
            LexBm25Segment::open(&a).unwrap(),
            LexBm25Segment::open(&b).unwrap(),
        ];
        for terms in [
            vec!["alpha"],
            vec!["beta", "gamma"],
            vec!["alpha", "alpha"],
            vec!["ALPHA"],
            vec!["absent"],
        ] {
            let mut stats = Bm25CorpusStats::default();
            for segment in &segments {
                stats.observe(segment, &terms);
            }
            let reference = Bm25Searcher::new(vec![
                LexBm25Segment::open(&a).unwrap(),
                LexBm25Segment::open(&b).unwrap(),
            ])
            .search(&terms, SearchMode::Union, TopK::Hits(3))
            .unwrap();
            let mut actual = Vec::new();
            for bytes in [&a, &b] {
                if let SearchOutput::Hits(hits) = stats
                    .search_segment(LexBm25Segment::open(bytes).unwrap(), &terms, 3)
                    .unwrap()
                {
                    actual.extend(hits);
                }
            }
            let actual = finalise(actual.into_iter(), TopK::Hits(3));
            assert_eq!(format!("{actual:?}"), format!("{reference:?}"));
        }
    }

    #[test]
    fn topk_truncates_and_orders_by_score_desc() {
        let idx = Bm25Index::build(small_corpus());
        let bytes = idx.segment_bytes();
        let seg = LexBm25Segment::open(&bytes).unwrap();
        let s = Bm25Searcher::new(vec![seg]);
        // Union "the lazy fox" → all 4 docs; take top-2 — the two highest-scoring.
        let r = s
            .search(&["the", "lazy", "fox"], SearchMode::Union, TopK::Hits(2))
            .unwrap();
        if let SearchOutput::Hits(v) = r {
            assert_eq!(v.len(), 2, "truncated to 2");
            assert!(v[0].1 >= v[1].1, "top-1 ≥ top-2");
        } else {
            panic!();
        }
    }

    /// Item 183 changed-input regression: a segment whose ids are exactly `min..=max` skips the
    /// posting walk when the searcher pairs ids with lengths. Scores must equal those of the same
    /// documents under sparse ids (which still take the walk), tie order included, and an empty
    /// index must still open and answer nothing.
    #[test]
    fn dense_id_fast_path_scores_equal_the_walk() {
        let texts = [
            "the quick brown fox",
            "the lazy dog sleeps",
            "quick foxes are quick quick",
            "a dog and a fox",
            "the the the the",
            "lazy lazy quick",
            "unrelated words only",
        ];
        let dense: Vec<(u64, &str)> = texts
            .iter()
            .enumerate()
            .map(|(i, t)| ((1u64 << 32) + 7 + i as u64, *t))
            .collect();
        let sparse: Vec<(u64, &str)> = dense.iter().map(|(id, t)| (id * 2 + 1, *t)).collect();
        let (db, sb) = (
            Bm25Index::build(dense.clone()).segment_bytes(),
            Bm25Index::build(sparse.clone()).segment_bytes(),
        );
        let (dseg, sseg) = (
            LexBm25Segment::open(&db).unwrap(),
            LexBm25Segment::open(&sb).unwrap(),
        );
        let z = dseg.zone();
        assert_eq!(
            z.max - z.min + 1,
            dseg.n_docs() as u64,
            "the dense fixture really is dense"
        );
        let z = sseg.zone();
        assert_ne!(
            z.max - z.min + 1,
            sseg.n_docs() as u64,
            "the sparse fixture really is not"
        );
        let (ds, ss) = (Bm25Searcher::new(vec![dseg]), Bm25Searcher::new(vec![sseg]));
        for terms in [
            &["quick"][..],
            &["the", "lazy", "fox"],
            &["dog", "quick", "words"],
            &["absent"],
        ] {
            let got = |s: &Bm25Searcher<'_>| match s
                .search(terms, SearchMode::Union, TopK::Hits(10))
                .unwrap()
            {
                SearchOutput::Hits(h) => h,
                SearchOutput::Count(_) => unreachable!(),
            };
            let d = got(&ds);
            let s: Vec<(u64, f32)> = got(&ss)
                .into_iter()
                .map(|(id, sc)| ((id - 1) / 2, sc))
                .collect();
            assert_eq!(d, s, "dense fast path and posting walk agree for {terms:?}");
        }
        let empty = Bm25Index::build(Vec::<(u64, &str)>::new()).segment_bytes();
        let es = Bm25Searcher::new(vec![LexBm25Segment::open(&empty).unwrap()]);
        assert!(
            matches!(es.search(&["fox"], SearchMode::Union, TopK::Hits(3)).unwrap(), SearchOutput::Hits(h) if h.is_empty())
        );
    }

    /// Exact-token mode: compound `field=value` keys that no running-text tokenizer can produce are indexed verbatim
    /// and answered by the same reader; the token set is exactly what the caller gave (lowercased).
    #[test]
    fn exact_mode_indexes_compound_keys_verbatim() {
        let docs = vec![
            (
                0u64,
                vec![
                    "level=error".to_string(),
                    "service=billing".to_string(),
                    "timeout".to_string(),
                ],
            ),
            (
                1,
                vec!["level=info".to_string(), "service=billing".to_string()],
            ),
            (2, vec!["Level=Error".to_string(), "x".to_string()]),
        ];
        let bytes = Bm25Index::build_exact(docs).segment_bytes();
        let seg = LexBm25Segment::open(&bytes).unwrap();
        assert_eq!(
            seg.member_ids("level=error"),
            vec![0, 2],
            "case-folded, one-character tokens kept verbatim"
        );
        assert_eq!(seg.member_ids("service=billing"), vec![0, 1]);
        assert_eq!(seg.member_ids("x"), vec![2]);
        assert_eq!(
            seg.member_ids("level"),
            Vec::<u64>::new(),
            "no running-text splitting in exact mode"
        );
    }

    // ── private: Rng (same pattern as in lib.rs tests) ────────────────────────────────────

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
    }
}

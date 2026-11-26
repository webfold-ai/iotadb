//! # Trigram postings — exact-substring candidates on the posting face
//!
//! The one retrieval capability lexigraph had that the engine did not: *substring* search. BM25
//! answers "which documents contain these words", which cannot find `PostingIndex` from `stingInd`,
//! and cannot find a string that is not a token at all (`"fn main"`, a hash prefix, a base64 blob).
//!
//! This is not a second index and not a second store: a trigram is a term, so its posting list is
//! a row of the posting face (`Table<String, Vec<u64>>` — the same primitive `PostingIndex` is
//! built on), and the lists are ascending and deduplicated exactly as that face requires. What is
//! new here is only the **term alphabet**: three bytes instead of a word.
//!
//! ```text
//!   doc bytes ──distinct byte trigrams──▶ Table<gram, Vec<doc id>>  (ascending, deduped)
//!   needle    ──its trigrams──▶ intersect their lists ──▶ CANDIDATES ──▶ caller verifies
//! ```
//!
//! ## The contract, stated exactly
//!
//! Trigram postings prove **presence of the grams, not of the string**. All trigrams of
//! `"abcd"` — `abc`, `bcd` — can appear in a document that never contains `abcd` (`abc…bcd`), so
//! [`TrigramIndex::candidates`] returns a **superset** of the matching documents, never a subset.
//! A caller that needs certainty verifies the candidates against the bytes it already has (the
//! path tree's blobs, a checkout, the chunk it indexed). That is the same split lexigraph's
//! `cgrep` had — candidates from the index, verification from the source — with the index now
//! inside the engine instead of behind a binary.
//!
//! Fusing the two arms is not reimplemented: [`crate::vector::rrf`] already exists and is tested.
//!
//! ## What it costs
//!
//! One posting slot per distinct trigram per document. Byte trigrams over UTF-8 are language
//! neutral (CJK included, which the word tokenizer is not), and they dedupe across a repeated
//! identifier for free. A needle shorter than three bytes has no trigrams: [`candidates`] then
//! returns every document, and the caller's verification decides — that is stated rather than
//! silently answered as "no results".
//!
//! [`candidates`]: TrigramIndex::candidates

use crate::Store;

/// Shorter than this and there is no trigram to look up.
pub const MIN_NEEDLE: usize = 3;

/// Trigram postings over a corpus of `(id, text)` pairs.
///
/// Ids are the caller's: a document id, a chunk id, a path hash — whatever the other arms use, so
/// the lists can be fused without a translation table.
pub struct TrigramIndex {
    postings: Store<String, Vec<u64>>,
    docs: usize,
    slots: usize,
}

impl TrigramIndex {
    /// Index every document's distinct byte trigrams.
    ///
    /// Order-free: each posting list is sorted and deduplicated after the build, so two callers
    /// that saw the same documents in different orders hold the same index. A document shorter
    /// than three bytes contributes nothing (it can still be found by a caller that scans, and it
    /// cannot match a needle long enough to have trigrams anyway).
    #[must_use]
    pub fn build<'a>(docs: impl IntoIterator<Item = (u64, &'a str)>) -> Self {
        let mut postings: Store<String, Vec<u64>> = Store::new();
        let mut docs_seen = 0usize;
        for (id, text) in docs {
            docs_seen += 1;
            let bytes = text.as_bytes();
            if bytes.len() < MIN_NEEDLE {
                continue;
            }
            // Pack each trigram into a u32 and dedupe by SORTING: a per-document linear
            // containment scan is O(trigrams²), which measured 90 s on an 8 MiB corpus — the
            // sort is O(n log n) and lands the same corpus in ~1 s.
            let mut packed: Vec<u32> = Vec::with_capacity(bytes.len());
            for w in bytes.windows(3) {
                packed.push((u32::from(w[0]) << 16) | (u32::from(w[1]) << 8) | u32::from(w[2]));
            }
            packed.sort_unstable();
            packed.dedup();
            for g in packed {
                postings.push(gram_key(&[(g >> 16) as u8, (g >> 8) as u8, g as u8]), id);
            }
        }
        let mut slots = 0usize;
        for (_, ids) in postings.iter() {
            slots += ids.len();
        }
        // Normalise: ascending, deduplicated — the posting face's own rule, so a reader may
        // intersect two lists with a linear merge and trust the order.
        let mut normalised: Store<String, Vec<u64>> = Store::new();
        for (k, ids) in postings.iter() {
            let mut ids = ids.clone();
            ids.sort_unstable();
            ids.dedup();
            normalised.put(k.clone(), ids);
        }
        TrigramIndex { postings: normalised, docs: docs_seen, slots }
    }

    /// Documents indexed.
    #[must_use]
    pub fn docs(&self) -> usize {
        self.docs
    }

    /// Distinct terms (trigrams with at least one document).
    #[must_use]
    pub fn terms(&self) -> usize {
        self.postings.len()
    }

    /// Total posting slots — the index's size in entries, before any coding.
    #[must_use]
    pub fn slots(&self) -> usize {
        self.slots
    }

    /// Documents whose text contains every trigram of `needle` — a **superset** of the documents
    /// containing `needle` itself (see the module doc), ascending by id.
    ///
    /// A needle shorter than [`MIN_NEEDLE`] yields every document id, because no trigram narrows
    /// it: the honest answer is "not narrowed", not "not found".
    #[must_use]
    pub fn candidates(&self, needle: &str) -> Vec<u64> {
        let bytes = needle.as_bytes();
        if bytes.len() < MIN_NEEDLE {
            let mut all: Vec<u64> = Vec::new();
            for (_, ids) in self.postings.iter() {
                for id in ids {
                    if !all.contains(id) {
                        all.push(*id);
                    }
                }
            }
            all.sort_unstable();
            return all;
        }
        // The rarest trigram first: the shortest list is the one to walk, and every later list is
        // only a membership test against it.
        let mut grams: Vec<String> = Vec::new();
        for w in bytes.windows(3) {
            let key = gram_key(&[w[0], w[1], w[2]]);
            if !grams.contains(&key) {
                grams.push(key);
            }
        }
        let mut lists: Vec<Vec<u64>> = Vec::with_capacity(grams.len());
        for g in &grams {
            lists.push(self.postings.neighbors(g).to_vec());
        }
        lists.sort_by_key(Vec::len);
        let Some(shortest) = lists.first().cloned() else {
            return Vec::new();
        };
        let tail: Vec<&[u64]> = lists.iter().skip(1).map(Vec::as_slice).collect();
        shortest
            .into_iter()
            .filter(|id| tail.iter().all(|l| l.binary_search(id).is_ok()))
            .collect()
    }

    /// Whether any document has every trigram of `needle` — the count-free yes/no, for a caller
    /// that only wants to know if a full verify is worth starting.
    #[must_use]
    pub fn might_contain(&self, needle: &str) -> bool {
        !self.candidates(needle).is_empty()
    }

    /// Candidates verified against the caller's own text: the documents that really contain
    /// `needle`. `text_of` returns a document's text (the caller holds the corpus; this index
    /// deliberately does not keep a second copy of it).
    #[must_use]
    pub fn matches(
        &self,
        needle: &str,
        text_of: impl Fn(u64) -> Option<String>,
    ) -> Vec<u64> {
        self.candidates(needle)
            .into_iter()
            .filter(|id| text_of(*id).is_some_and(|t| t.contains(needle)))
            .collect()
    }
}

/// The term for a trigram: its three bytes escaped as two hex digits each.
///
/// Hex and not `String::from_utf8_lossy`, because a byte trigram is not a string — a lossy decode
/// would map distinct byte windows to one term and merge posting lists that must stay apart.
#[must_use]
fn gram_key(g: &[u8; 3]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(6);
    for b in g {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Magic of a serialized trigram segment.
pub const SEGMENT_MAGIC: &[u8; 4] = b"LXT1";
/// Format revision. `1` codes each posting list with the engine's own `codec::bitpack_i64` — the
/// same floor-select + frame-of-reference coder the `LXS2`/`LXS3` segments use, so this face costs
/// what the other faces cost and nothing new is invented.
pub const SEGMENT_VERSION: u32 = 1;

/// Header size: magic, version, docs, terms, slots.
pub const SEGMENT_HEADER: usize = 4 + 4 + 8 + 8 + 8;

impl TrigramIndex {
    /// Bytes per posting slot as raw `u64`s — the baseline the coded form is measured against.
    #[must_use]
    pub fn raw_bytes(&self) -> usize {
        self.slots * std::mem::size_of::<u64>()
    }

    /// Serialize the index: header, then per term a 3-byte gram and its coded posting list.
    ///
    /// Terms ascend by gram bytes and each list ascends, so the bytes are a function of the corpus
    /// (the property every segment in this engine has), and the lists are delta-coded at the width
    /// they actually occupy rather than at 64 bits.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut terms: Vec<(&String, &Vec<u64>)> = Vec::new();
        for (k, ids) in self.postings.iter() {
            terms.push((k, ids));
        }
        terms.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let mut out = Vec::with_capacity(SEGMENT_HEADER + terms.len() * 16);
        out.extend_from_slice(SEGMENT_MAGIC);
        out.extend_from_slice(&SEGMENT_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.docs as u64).to_le_bytes());
        out.extend_from_slice(&(terms.len() as u64).to_le_bytes());
        out.extend_from_slice(&(self.slots as u64).to_le_bytes());
        debug_assert_eq!(out.len(), SEGMENT_HEADER);
        for (gram, ids) in terms {
            let raw = gram_bytes(gram);
            out.extend_from_slice(&raw);
            let vals: Vec<i64> = ids.iter().map(|i| *i as i64).collect();
            let block = wirefold::codec::bitpack_i64(&vals);
            out.extend_from_slice(&(block.len() as u32).to_le_bytes());
            out.extend_from_slice(&block);
        }
        out
    }

    /// Read a segment back. `None` for foreign, truncated or inconsistent bytes — a short segment
    /// is refused, never read past.
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < SEGMENT_HEADER || &bytes[0..4] != SEGMENT_MAGIC {
            return None;
        }
        let u32_at = |at: usize| -> Option<u32> {
            Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
        };
        let u64_at = |at: usize| -> Option<u64> {
            Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
        };
        if u32_at(4)? != SEGMENT_VERSION {
            return None;
        }
        let docs = usize::try_from(u64_at(8)?).ok()?;
        let terms = usize::try_from(u64_at(16)?).ok()?;
        let slots = usize::try_from(u64_at(24)?).ok()?;
        let mut at = SEGMENT_HEADER;
        let mut postings: Store<String, Vec<u64>> = Store::new();
        let mut slots_seen = 0usize;
        for _ in 0..terms {
            let raw: [u8; 3] = bytes.get(at..at + 3)?.try_into().ok()?;
            at += 3;
            let len = u32_at(at)? as usize;
            at += 4;
            let block = bytes.get(at..at + len)?;
            at += len;
            let vals = wirefold::codec::bitunpack_i64(block);
            let ids: Vec<u64> = vals.iter().map(|v| *v as u64).collect();
            slots_seen += ids.len();
            postings.put(gram_string(raw), ids);
        }
        if slots_seen != slots || at != bytes.len() {
            return None;
        }
        Some(TrigramIndex { postings, docs, slots })
    }
}

/// A gram key's three bytes, from its six hex characters.
fn gram_bytes(gram: &str) -> [u8; 3] {
    let b = gram.as_bytes();
    let mut out = [0u8; 3];
    for i in 0..3 {
        let hi = hex_val(b[i * 2]);
        let lo = hex_val(b[i * 2 + 1]);
        out[i] = (hi << 4) | lo;
    }
    out
}

fn hex_val(c: u8) -> u8 {
    match c {
        b'0'..=b'9' => c - b'0',
        b'a'..=b'f' => c - b'a' + 10,
        _ => 0,
    }
}

/// Rebuild the hex key of a three-byte gram — the same string [`gram_key`] produces.
fn gram_string(g: [u8; 3]) -> String {
    gram_key(&g)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus() -> Vec<(u64, &'static str)> {
        vec![
            (0, "pub struct PostingIndex { postings: Vec<u64> }"),
            (1, "fn gram_matrix(a: &[f32]) -> f32 { 0.0 }"),
            (2, "the quick brown fox jumps over the lazy dog"),
            (3, "x"),
        ]
    }

    #[test]
    fn a_substring_that_is_not_a_token_is_found() {
        let idx = TrigramIndex::build(corpus());
        let hits = idx.candidates("stingInd");
        assert_eq!(hits, vec![0], "no word tokenizer can produce `stingInd`; trigrams can");
        assert_eq!(idx.candidates("gram_matrix"), vec![1]);
        assert!(idx.candidates("no such text anywhere").is_empty());
    }

    #[test]
    fn candidates_are_a_superset_and_verification_is_the_caller_s() {
        let idx = TrigramIndex::build(corpus());
        // Every true match is in the candidate set (no false negatives is the whole contract).
        for needle in ["PostingIndex", "brown fox", "Vec<u64>", "f32", "postings: Vec"] {
            let candidates = idx.candidates(needle);
            for (id, text) in corpus() {
                if text.contains(needle) {
                    assert!(candidates.contains(&id), "{needle} in {id} but not a candidate");
                }
            }
        }
        // And verification against the caller's text removes the false positives.
        assert_eq!(idx.matches("stingInd", |id| {
            corpus().into_iter().find(|(i, _)| *i == id).map(|(_, t)| t.to_string())
        }), vec![0]);
    }

    #[test]
    fn a_short_needle_returns_every_document_instead_of_nothing() {
        let idx = TrigramIndex::build(corpus());
        // Document 3 is one byte, so it has no trigram and is not in the index at all — the
        // un-narrowed answer is "every document the index holds", not "every document".
        let all = idx.candidates("ab");
        assert_eq!(all, vec![0, 1, 2], "no trigram narrows a two-byte needle");
        assert!(idx.might_contain("ab"));
        assert!(!idx.might_contain("zzzzzzzz"));
    }

    #[test]
    fn the_index_is_order_free_and_dedupes_a_repeated_phrase() {
        let a = TrigramIndex::build(corpus());
        let mut reversed = corpus();
        reversed.reverse();
        let b = TrigramIndex::build(reversed);
        assert_eq!(a.slots(), b.slots(), "same corpus, same slot count");
        for needle in ["PostingIndex", "brown", "lazy dog"] {
            assert_eq!(a.candidates(needle), b.candidates(needle));
        }
        // A repeated trigram ("aaa") is one slot, not one per occurrence.
        let one = TrigramIndex::build(vec![(9u64, "aaaaaa")]);
        assert_eq!(one.candidates("aaa"), vec![9]);
        assert_eq!(one.slots(), 1);
    }

    #[test]
    fn the_two_arms_fuse_through_the_engines_own_rrf() {
        // The lexical arm is a ranked list; the trigram arm is a candidate set sorted by id. RRF
        // takes ranked id lists, so the candidate set becomes one by construction — and the
        // document both arms agree on must outrank a document only one arm returned.
        let idx = TrigramIndex::build(corpus());
        let lexical: Vec<u64> = vec![2, 1, 0];
        let trigram: Vec<u64> = idx.candidates("PostingIndex");
        let fused = crate::vector::rrf(&[&lexical, &trigram], 60.0);
        assert_eq!(fused[0].0, 0, "both arms returned document 0: {:?}", fused);
        assert_eq!(fused.len(), 3);
    }

    #[test]
    fn the_coded_form_round_trips_and_costs_less_than_raw_u64s() {
        let idx = TrigramIndex::build(corpus());
        let bytes = idx.encode();
        let back = TrigramIndex::decode(&bytes).expect("own bytes decode");
        assert_eq!(back.docs(), idx.docs());
        assert_eq!(back.terms(), idx.terms());
        assert_eq!(back.slots(), idx.slots());
        for needle in ["PostingIndex", "brown", "stingInd", "lazy dog"] {
            assert_eq!(back.candidates(needle), idx.candidates(needle), "{needle}");
        }
        // Coding pays at SCALE, not on a six-document toy: a small list's block header is bigger
        // than its payload, which is the honest reason the format is a segment and not the
        // in-memory form. One gram over 5,000 ascending ids is the case that matters.
        let wide = TrigramIndex::build((0u64..5_000).map(|i| (i, "abcdef")));
        assert!(
            wide.encode().len() * 4 < wide.raw_bytes(),
            "coded {} bytes vs raw {} bytes",
            wide.encode().len(),
            wide.raw_bytes()
        );

        // Foreign, truncated and inconsistent bytes are refused.
        assert!(TrigramIndex::decode(b"not a segment").is_none());
        assert!(TrigramIndex::decode(&bytes[..bytes.len() - 1]).is_none());
        let mut wrong = bytes.clone();
        wrong[24] ^= 0xff; // slots field no longer matches the lists
        assert!(TrigramIndex::decode(&wrong).is_none());
    }

    #[test]
    fn byte_trigrams_work_outside_ascii() {
        let idx = TrigramIndex::build(vec![(1u64, "отчёт о состоянии"), (2u64, "report status")]);
        assert_eq!(idx.candidates("тчёт"), vec![1], "byte trigrams, not chars");
        assert_eq!(idx.candidates("eport"), vec![2]);
    }
}

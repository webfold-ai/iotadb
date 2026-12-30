//! # `iotadb-bm25` — the ONE BM25 formula.
//!
//! Owner rule (2026-11-16): BM25 has one home, iotaDB. Before this crate the same Okapi BM25 math
//! was written out five times (iotaDB `lex_bm25`, memoryfold `lexical_score` and `doctree`, webfold
//! `postings` and `corpus/doctree`). Every one of them now calls these functions; index structures
//! (who stores postings, how documents are split) stay where they are, the scoring does not.
//!
//! The formula is the Lucene/Tantivy default:
//!
//! * `idf(df, N)   = ln(1 + (N - df + 0.5) / (df + 0.5))` — non-negative for `df <= N`;
//! * `tf_norm(tf)  = tf * (k1 + 1) / (tf + k1 * (1 - b + b * (dl / avgdl)))`;
//! * `term         = idf * tf_norm`.
//!
//! The operation order is fixed (it is part of the contract): scores are bit-identical for every
//! caller that passes the same inputs, f32 or f64. No dependencies, so a WASM or `no_std`-adjacent
//! consumer pays nothing for it.

#![deny(missing_docs)]

use core::ops::{Add, Div, Mul, Sub};

/// BM25 `k1`, the term-frequency saturation point (Lucene/Tantivy default).
pub const K1: f64 = 1.2;
/// BM25 `b`, the length-normalisation strength (Lucene/Tantivy default).
pub const B: f64 = 0.75;

/// The two BM25 hyper-parameters. [`Params::default`] is `k1 = 1.2, b = 0.75`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Params {
    /// Term-frequency saturation.
    pub k1: f64,
    /// Length-normalisation strength, `0.0` (none) to `1.0` (full).
    pub b: f64,
}

impl Default for Params {
    fn default() -> Self {
        Self { k1: K1, b: B }
    }
}

/// The float types the formula is evaluated in. Implemented for `f32` and `f64` only.
pub trait Real:
    Copy + Add<Output = Self> + Sub<Output = Self> + Mul<Output = Self> + Div<Output = Self>
{
    /// Convert a constant or parameter (stored as `f64`) into this type. For `f32` this is the
    /// nearest `f32`, the same value the old inline `1.2f32` literals had.
    fn from_f64(v: f64) -> Self;
    /// Natural logarithm.
    fn ln(self) -> Self;
}

impl Real for f32 {
    #[inline]
    fn from_f64(v: f64) -> Self {
        v as f32
    }
    #[inline]
    fn ln(self) -> Self {
        f32::ln(self)
    }
}

impl Real for f64 {
    #[inline]
    fn from_f64(v: f64) -> Self {
        v
    }
    #[inline]
    fn ln(self) -> Self {
        f64::ln(self)
    }
}

/// Inverse document frequency: `ln((N - df + 0.5) / (df + 0.5) + 1)`.
#[inline]
#[must_use]
pub fn idf<T: Real>(df: T, n_docs: T) -> T {
    // Exact half and one. Integer bits keep the pinned translator off raw float literals.
    let half = T::from_f64(f64::from_bits(0x3fe0_0000_0000_0000));
    ((n_docs - df + half) / (df + half) + T::from_f64(f64::from_bits(0x3ff0_0000_0000_0000))).ln()
}

/// Saturating, length-normalised term frequency: `tf (k1 + 1) / (tf + k1 (1 - b + b (dl / avgdl)))`.
/// `doc_len` is the document's token count and `avgdl` the corpus mean; the caller guards
/// `avgdl > 0` the way its index defines an empty corpus.
#[inline]
#[must_use]
pub fn tf_norm<T: Real>(tf: T, doc_len: T, avgdl: T, params: Params) -> T {
    let one = T::from_f64(f64::from_bits(0x3ff0_0000_0000_0000));
    let k1 = T::from_f64(params.k1);
    let b = T::from_f64(params.b);
    let length_norm = one - b + b * (doc_len / avgdl);
    (tf * (k1 + one)) / (tf + k1 * length_norm)
}

/// One term's BM25 contribution to one document: [`idf`] times [`tf_norm`].
#[inline]
#[must_use]
pub fn term<T: Real>(tf: T, df: T, n_docs: T, doc_len: T, avgdl: T, params: Params) -> T {
    idf(df, n_docs) * tf_norm(tf, doc_len, avgdl, params)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Hand-computed: N = 4, df = 2 -> idf = ln(1 + 2.5 / 2.5) = ln 2.
    #[test]
    fn idf_matches_the_lucene_default() {
        let v: f64 = idf(2.0, 4.0);
        assert!((v - 2f64.ln()).abs() < 1e-12, "{v}");
        let v: f64 = idf(0.0, 4.0);
        assert!((v - 10f64.ln()).abs() < 1e-12, "{v}");
    }

    // dl == avgdl -> length_norm == 1 -> tf_norm(1) == (k1 + 1) / (1 + k1) == 1.
    #[test]
    fn tf_norm_is_one_for_one_occurrence_at_average_length() {
        let v: f64 = tf_norm(1.0, 4.0, 4.0, Params::default());
        assert!((v - 1.0).abs() < 1e-12, "{v}");
    }

    #[test]
    fn rarer_terms_and_shorter_documents_score_higher() {
        let p = Params::default();
        let rare: f32 = term(1.0, 1.0, 100.0, 10.0, 10.0, p);
        let common: f32 = term(1.0, 50.0, 100.0, 10.0, 10.0, p);
        assert!(rare > common);
        let short: f32 = term(1.0, 5.0, 100.0, 5.0, 10.0, p);
        let long: f32 = term(1.0, 5.0, 100.0, 20.0, 10.0, p);
        assert!(short > long);
    }

    #[test]
    fn b_zero_drops_length_normalisation() {
        let p = Params { k1: 1.2, b: 0.0 };
        let a: f64 = tf_norm(2.0, 5.0, 10.0, p);
        let c: f64 = tf_norm(2.0, 50.0, 10.0, p);
        assert_eq!(a, c);
    }

    // The exact operation order is part of the contract: f32 results equal the expression the
    // callers wrote before this crate existed, bit for bit.
    #[test]
    fn f32_is_bit_identical_to_the_previous_inline_expression() {
        let (tf, df, n, dl, avgdl) = (3.0f32, 7.0f32, 123.0f32, 41.0f32, 37.5f32);
        let (k1, b) = (1.2f32, 0.75f32);
        let old_idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
        let old_tf = (tf * (k1 + 1.0)) / (tf + k1 * (1.0 - b + b * (dl / avgdl)));
        assert_eq!(
            term(tf, df, n, dl, avgdl, Params::default()).to_bits(),
            (old_idf * old_tf).to_bits()
        );
    }
}

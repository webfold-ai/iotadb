//! The extraction root for Charon and Aeneas.
//!
//! The modules below are the **real** sources, included by `#[path]`, so the extracted
//! definitions are the ones the library builds. The wrappers only fix concrete types and give
//! Charon named roots; they restate no formula.
//!
//! What is extracted:
//!
//! * `bm25` — the one BM25 formula (`bm25/src/lib.rs`), the same file every caller in the
//!   workspace scores with. It is generic over `f32` and `f64`; the float boundary is written
//!   down in `proofs/boundary-axioms.txt`.
//! * `frame` and `crc32` — the journal's framing (`iotadb-log/src/frame.rs`,
//!   `iotadb-log/src/crc32.rs`), which is the integer-only core the journal-fold model
//!   (`proofs/lean/Iotadb/Journal.lean`) is about.
//!
//! Regenerate and check with:
//!
//! ```sh
//! cargo run --manifest-path proofs/runner/Cargo.toml -- regen --check
//! ```

#![forbid(unsafe_code)]

#[path = "../../../bm25/src/lib.rs"]
pub mod bm25;

#[path = "../../../iotadb-log/src/crc32.rs"]
pub mod crc32;

#[path = "../../../iotadb-log/src/frame.rs"]
pub mod frame;

/// The BM25 inverse document frequency, in `f64`.
///
/// The formula is `bm25::idf`; this wrapper only fixes the width so the extraction has a
/// concrete root.
pub fn w_bm25_idf_f64(df: f64, n_docs: f64) -> f64 {
    bm25::idf(df, n_docs)
}

/// The BM25 length-normalised term frequency, in `f64`.
pub fn w_bm25_tf_norm_f64(tf: f64, doc_len: f64, avgdl: f64, k1: f64, b: f64) -> f64 {
    bm25::tf_norm(tf, doc_len, avgdl, bm25::Params { k1, b })
}

/// One term's BM25 contribution, in `f64`.
pub fn w_bm25_term_f64(tf: f64, df: f64, n_docs: f64, doc_len: f64, avgdl: f64, k1: f64, b: f64) -> f64 {
    bm25::term(tf, df, n_docs, doc_len, avgdl, bm25::Params { k1, b })
}

/// The journal's CRC-32 of a payload, as the frame header carries it.
pub fn w_crc32(payload: &[u8]) -> u32 {
    crc32::crc32(payload)
}

/// The number of bytes a frame occupies on the disk: the header plus the payload.
///
/// This is the arithmetic the recovery scan's "is the payload whole?" test is about, so it is
/// extracted from the real header constant rather than restated here.
pub fn w_frame_size(payload: &[u8]) -> u32 {
    (frame::HEADER_LEN + payload.len()) as u32
}

/// The header's length: eight bytes (a length and a CRC).
pub fn w_header_len() -> u32 {
    frame::HEADER_LEN as u32
}

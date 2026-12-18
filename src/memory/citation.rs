//! `citation` — exact, verifiable citations into a source document.
//!
//! The competitor this replaces grounds a quote by **fuzzy substring match**: it asks a model
//! for a quote, then searches the document for something close enough and cites *that*. The
//! quote and the document can therefore disagree, and nobody can tell from the citation alone.
//!
//! A [`Citation`] here is **exact**: it carries the byte range into the source text, the quote
//! that must appear at exactly those bytes, and a digest of the quote.
//! [`verify`] re-derives all three from the source text and rejects any disagreement —
//!
//! - the range does not slice on a char boundary,
//! - the text at that range is not byte-for-byte the quote (the classic "one character was
//!   edited" case),
//! - the quote digest does not match,
//! - the page range disagrees with the `<!-- page N -->` markers.
//!
//! So a citation is checkable by anyone holding the document, with no model in the loop.
//!
//! [`cite_from_tree_hit`] builds one from a [`crate::memory::doctree`] hit (a section of a document,
//! with a page range and a heading path already attached), so the retrieval path and the
//! citation path share one notion of "where in the document this text came from".
//!
//! JSON in and out goes through `wirefold::codec::syntax` — never `serde_json`.

use crate::memory::doctree::{DocTree, PageIndex, TreeHit};
use crate::memory::json_compat::{jnum, jstr, TermExt};
use wirefold::codec::syntax::SyntaxTerm;

/// A capture-side pointer back to the archived original of a web document — exactly the fields
/// `webfold_capture` returns. Present on web-sourced citations; `None` for documents with no
/// archive behind them (a local file, a memory record, a generated document).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveRef {
    /// Path of the WARC file holding the capture.
    pub warc_file: String,
    /// Capture-tool record id within that file.
    pub record_id: String,
    /// Byte offset of the payload inside the record.
    pub offset: u64,
    /// Payload length in bytes.
    pub length: u64,
    /// Hex digest of the payload, as the capture tool reported it.
    pub payload_digest: String,
}

/// What a citation needs to know about where its document came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceInfo {
    /// Stable source coordinate — the `source_id` a [`crate::memory::MemoryRecord`] carries.
    pub source_id: String,
    /// Archive pointer, when the source is a web capture.
    pub archive: Option<ArchiveRef>,
}

impl SourceInfo {
    /// A source with no archive behind it.
    #[must_use]
    pub fn new(source_id: impl Into<String>) -> Self {
        Self {
            source_id: source_id.into(),
            archive: None,
        }
    }

    /// Attach an archive pointer.
    #[must_use]
    pub fn with_archive(mut self, archive: ArchiveRef) -> Self {
        self.archive = Some(archive);
        self
    }
}

/// One verifiable citation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Citation {
    /// The source document this quote came from.
    pub source_id: String,
    /// Archive pointer, when the source is a web capture.
    pub archive: Option<ArchiveRef>,
    /// Section headings from the document root down to (but excluding) the quoted section.
    pub heading_path: Vec<String>,
    /// Inclusive 1-based page span, when the document carries page markers.
    pub page_range: Option<(u32, u32)>,
    /// Byte range into the source text. Slicing `doc[byte_range.0..byte_range.1]` must yield
    /// exactly `quote`.
    pub byte_range: (usize, usize),
    /// The quoted text — an exact substring of the source, never a paraphrase.
    pub quote: String,
    /// Hex digest of `quote`, so a citation can be checked without the source in hand.
    pub quote_sha: String,
}

/// Why a citation did not verify.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CitationError {
    /// The requested range is empty.
    EmptyQuote,
    /// The range runs past the end of the text, or starts after it ends.
    RangeOutOfBounds {
        /// Stated start.
        start: usize,
        /// Stated end.
        end: usize,
        /// Length of the text being cited.
        text_len: usize,
    },
    /// The range starts or ends inside a multi-byte character.
    NotCharBoundary {
        /// The offending offset.
        offset: usize,
    },
    /// The bytes at the range are not the quote — the document changed, or the citation lies.
    TextMismatch {
        /// The quote the citation claims.
        expected: String,
        /// What is actually at the byte range.
        found: String,
    },
    /// The quote digest does not match the quote.
    DigestMismatch {
        /// Digest the citation claims.
        expected: String,
        /// Digest recomputed from the quote.
        found: String,
    },
    /// The stated page range disagrees with the document's page markers.
    PageRangeMismatch {
        /// Page range the citation claims.
        claimed: (u32, u32),
        /// Page range the markers imply for that byte range.
        actual: (u32, u32),
    },
    /// The citation's own bytes are internally inconsistent (bad digest on its own quote).
    SelfInconsistent(Box<CitationError>),
}

impl std::fmt::Display for CitationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyQuote => write!(f, "citation quote is empty"),
            Self::RangeOutOfBounds {
                start,
                end,
                text_len,
            } => write!(
                f,
                "byte range {start}..{end} is out of bounds for a {text_len}-byte source"
            ),
            Self::NotCharBoundary { offset } => {
                write!(
                    f,
                    "byte offset {offset} is inside a character, not a boundary"
                )
            }
            Self::TextMismatch { expected, found } => write!(
                f,
                "source does not carry the quoted text: expected {expected:?}, found {found:?}"
            ),
            Self::DigestMismatch { expected, found } => write!(
                f,
                "quote digest mismatch: citation says {expected}, quote hashes to {found}"
            ),
            Self::PageRangeMismatch { claimed, actual } => write!(
                f,
                "citation claims pages {}..{} but the page markers say {}..{}",
                claimed.0, claimed.1, actual.0, actual.1
            ),
            Self::SelfInconsistent(inner) => write!(f, "citation is not self-consistent: {inner}"),
        }
    }
}

impl std::error::Error for CitationError {}

/// Hex digest of a quote: BLAKE2b-128 via hashtrinity, hex-encoded via hashtrinity.
///
/// 128 bits is far past collision risk for a text quote and keeps the citation JSON readable;
/// the algorithm is hashtrinity's because hashtrinity is this workspace's standard library.
#[must_use]
pub fn quote_digest(quote: &str) -> String {
    let bytes = wirefold::crypto::blake2::blake2b(quote.as_bytes(), 16);
    wirefold::hex::encode(&bytes)
}

/// Build a citation for one section of a [`DocTree`].
///
/// `quote_range` is a byte range **relative to the section** (i.e. into
/// `tree.section_text(hit.node_id)`); the citation stores the absolute range into the whole
/// document, which is what a verifier slices. Defaults to the whole section when `None`.
///
/// # Errors
///
/// [`CitationError::EmptyQuote`] for an empty range, [`CitationError::RangeOutOfBounds`] or
/// [`CitationError::NotCharBoundary`] when the range does not slice the section cleanly.
pub fn cite_from_tree_hit(
    tree: &DocTree,
    hit: &TreeHit,
    source: &SourceInfo,
    quote_range: Option<(usize, usize)>,
) -> Result<Citation, CitationError> {
    let section = tree.section_text(hit.node_id);
    let (start, end) = quote_range.unwrap_or((0, section.len()));
    if start >= end {
        return Err(CitationError::EmptyQuote);
    }
    if end > section.len() || start > end {
        return Err(CitationError::RangeOutOfBounds {
            start,
            end,
            text_len: section.len(),
        });
    }
    if !section.is_char_boundary(start) || !section.is_char_boundary(end) {
        return Err(CitationError::NotCharBoundary {
            offset: if section.is_char_boundary(start) {
                end
            } else {
                start
            },
        });
    }
    let quote = &section[start..end];
    // The section's own text is the document at `hit.byte_range` — re-check, so a Citation can
    // never claim a range the document does not actually back.
    let absolute = (hit.byte_range.0 + start, hit.byte_range.0 + end);
    let document = tree.source();
    let actual = document
        .get(absolute.0..absolute.1)
        .ok_or(CitationError::RangeOutOfBounds {
            start: absolute.0,
            end: absolute.1,
            text_len: document.len(),
        })?;
    if actual != quote {
        return Err(CitationError::SelfInconsistent(Box::new(
            CitationError::TextMismatch {
                expected: quote.to_string(),
                found: actual.to_string(),
            },
        )));
    }
    Ok(Citation {
        source_id: source.source_id.clone(),
        archive: source.archive.clone(),
        heading_path: hit.heading_path.clone(),
        page_range: page_range_for(tree.source(), absolute.0, absolute.1),
        byte_range: absolute,
        quote: quote.to_string(),
        quote_sha: quote_digest(quote),
    })
}

/// The inclusive page span the document's own markers give for `doc[start..end]`.
///
/// Derived from the QUOTE's bytes rather than copied from a tree hit: a section's byte range
/// runs up to the next section's heading line, which means it includes the `<!-- page N -->`
/// line that opens the next page. A citation of the whole section therefore genuinely spans
/// into that page, and saying so is what makes [`verify`] able to re-derive it.
fn page_range_for(doc: &str, start: usize, end: usize) -> Option<(u32, u32)> {
    let pages = PageIndex::build(doc);
    if !pages.has_markers() {
        return None;
    }
    Some((
        pages.page_at(start) as u32,
        pages.page_at(end.saturating_sub(1)) as u32,
    ))
}

/// Build a citation straight from a byte range into a source text — no tree needed. The page
/// range is derived from the text's own `<!-- page N -->` markers, and omitted when it has none.
///
/// # Errors
///
/// As [`cite_from_tree_hit`]: bounds and char-boundary checks.
pub fn cite_range(
    doc_text: &str,
    source: &SourceInfo,
    byte_range: (usize, usize),
    heading_path: Vec<String>,
) -> Result<Citation, CitationError> {
    let (start, end) = byte_range;
    if start >= end {
        return Err(CitationError::EmptyQuote);
    }
    if end > doc_text.len() || start > end {
        return Err(CitationError::RangeOutOfBounds {
            start,
            end,
            text_len: doc_text.len(),
        });
    }
    if !doc_text.is_char_boundary(start) || !doc_text.is_char_boundary(end) {
        return Err(CitationError::NotCharBoundary {
            offset: if doc_text.is_char_boundary(start) {
                end
            } else {
                start
            },
        });
    }
    let quote = doc_text[start..end].to_string();
    let page_range = page_range_for(doc_text, start, end);
    Ok(Citation {
        source_id: source.source_id.clone(),
        archive: source.archive.clone(),
        heading_path,
        page_range,
        byte_range: (start, end),
        quote_sha: quote_digest(&quote),
        quote,
    })
}

/// Verify a citation against the source text it claims to come from.
///
/// This is the whole point: exact bytes, not a fuzzy match. The source text is the ground
/// truth; a citation that does not match it byte-for-byte is rejected, and so is one whose
/// page range disagrees with the document's own page markers.
///
/// # Errors
///
/// The first failing check: bounds, char boundary, text equality, quote digest, then page
/// range.
pub fn verify(citation: &Citation, doc_text: &str) -> Result<(), CitationError> {
    let (start, end) = citation.byte_range;
    if end > doc_text.len() || start > end {
        return Err(CitationError::RangeOutOfBounds {
            start,
            end,
            text_len: doc_text.len(),
        });
    }
    if !doc_text.is_char_boundary(start) {
        return Err(CitationError::NotCharBoundary { offset: start });
    }
    if !doc_text.is_char_boundary(end) {
        return Err(CitationError::NotCharBoundary { offset: end });
    }
    let found = &doc_text[start..end];
    if found != citation.quote {
        return Err(CitationError::TextMismatch {
            expected: citation.quote.clone(),
            found: found.to_string(),
        });
    }
    let digest = quote_digest(found);
    if digest != citation.quote_sha {
        return Err(CitationError::DigestMismatch {
            expected: citation.quote_sha.clone(),
            found: digest,
        });
    }
    // Page markers are the document's own pagination. A citation that states a page range has
    // to agree with them; a markerless document can only be page 1..1.
    let pages = PageIndex::build(doc_text);
    let actual = (
        pages.page_at(start) as u32,
        pages.page_at(end.saturating_sub(1)) as u32,
    );
    let expected = citation.page_range.unwrap_or((1, 1));
    if (pages.has_markers() || citation.page_range.is_some()) && expected != actual {
        return Err(CitationError::PageRangeMismatch {
            claimed: expected,
            actual,
        });
    }
    Ok(())
}

/// Whether the citation verifies — the boolean form of [`verify`].
#[must_use]
pub fn is_valid(citation: &Citation, doc_text: &str) -> bool {
    verify(citation, doc_text).is_ok()
}

// ── JSON (hashtrinity only) ────────────────────────────────────────────────────────────────────

impl Citation {
    /// Render as a [`SyntaxTerm`] object, ready for `render_surface(.., Surface::Json)`.
    #[must_use]
    pub fn to_json(&self) -> SyntaxTerm {
        let mut fields: Vec<(String, SyntaxTerm)> =
            vec![("source_id".into(), jstr(self.source_id.clone()))];
        fields.push((
            "archive".into(),
            match &self.archive {
                None => SyntaxTerm::Nb,
                Some(a) => a.to_json(),
            },
        ));
        fields.push((
            "heading_path".into(),
            SyntaxTerm::Fourth(self.heading_path.iter().map(|h| jstr(h.clone())).collect()),
        ));
        fields.push((
            "page_range".into(),
            match self.page_range {
                None => SyntaxTerm::Nb,
                Some((start, end)) => SyntaxTerm::Fourth(vec![jnum(start), jnum(end)]),
            },
        ));
        fields.push((
            "byte_range".into(),
            SyntaxTerm::Fourth(vec![jnum(self.byte_range.0), jnum(self.byte_range.1)]),
        ));
        fields.push(("quote".into(), jstr(self.quote.clone())));
        fields.push(("quote_sha".into(), jstr(self.quote_sha.clone())));
        SyntaxTerm::Bu(fields)
    }

    /// Parse from a [`SyntaxTerm`] object as produced by [`Citation::to_json`].
    ///
    /// # Errors
    ///
    /// A string when a required field is missing or has the wrong shape; the string names the
    /// field so a malformed citation is diagnosable without a parser stack.
    pub fn from_json(term: &SyntaxTerm) -> Result<Self, String> {
        let source_id = term
            .get("source_id")
            .and_then(SyntaxTerm::as_str)
            .ok_or("citation: missing source_id")?
            .to_string();
        let archive = match term.get("archive") {
            None | Some(SyntaxTerm::Nb) => None,
            Some(node) => Some(ArchiveRef::from_json(node)?),
        };
        let heading_path = term
            .get("heading_path")
            .and_then(SyntaxTerm::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(SyntaxTerm::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let page_range = match term.get("page_range").and_then(SyntaxTerm::as_array) {
            None => None,
            Some(pair) if pair.len() == 2 => Some((
                pair[0]
                    .as_u64()
                    .ok_or("citation: page_range[0] is not a number")? as u32,
                pair[1]
                    .as_u64()
                    .ok_or("citation: page_range[1] is not a number")? as u32,
            )),
            Some(_) => return Err("citation: page_range must be [start, end]".to_string()),
        };
        let byte_range = term
            .get("byte_range")
            .and_then(SyntaxTerm::as_array)
            .filter(|pair| pair.len() == 2)
            .ok_or("citation: missing byte_range")?;
        let byte_range = (
            byte_range[0]
                .as_u64()
                .ok_or("citation: byte_range[0] is not a number")? as usize,
            byte_range[1]
                .as_u64()
                .ok_or("citation: byte_range[1] is not a number")? as usize,
        );
        let quote = term
            .get("quote")
            .and_then(SyntaxTerm::as_str)
            .ok_or("citation: missing quote")?
            .to_string();
        let quote_sha = term
            .get("quote_sha")
            .and_then(SyntaxTerm::as_str)
            .ok_or("citation: missing quote_sha")?
            .to_string();
        Ok(Self {
            source_id,
            archive,
            heading_path,
            page_range,
            byte_range,
            quote,
            quote_sha,
        })
    }

    /// The citation as JSON text.
    #[must_use]
    pub fn to_json_string(&self) -> String {
        wirefold::codec::syntax::render_surface(
            &self.to_json(),
            wirefold::codec::syntax::Surface::Json,
        )
    }
}

impl ArchiveRef {
    /// Render as a [`SyntaxTerm`] object.
    #[must_use]
    pub fn to_json(&self) -> SyntaxTerm {
        SyntaxTerm::Bu(vec![
            ("warc_file".into(), jstr(self.warc_file.clone())),
            ("record_id".into(), jstr(self.record_id.clone())),
            ("offset".into(), jnum(self.offset)),
            ("length".into(), jnum(self.length)),
            ("payload_digest".into(), jstr(self.payload_digest.clone())),
        ])
    }

    /// Parse from a [`SyntaxTerm`] object.
    ///
    /// # Errors
    ///
    /// A string naming the missing or malformed field.
    pub fn from_json(term: &SyntaxTerm) -> Result<Self, String> {
        Ok(Self {
            warc_file: term
                .get("warc_file")
                .and_then(SyntaxTerm::as_str)
                .ok_or("archive: missing warc_file")?
                .to_string(),
            record_id: term
                .get("record_id")
                .and_then(SyntaxTerm::as_str)
                .ok_or("archive: missing record_id")?
                .to_string(),
            offset: term
                .get("offset")
                .and_then(SyntaxTerm::as_u64)
                .ok_or("archive: missing offset")?,
            length: term
                .get("length")
                .and_then(SyntaxTerm::as_u64)
                .ok_or("archive: missing length")?,
            payload_digest: term
                .get("payload_digest")
                .and_then(SyntaxTerm::as_str)
                .ok_or("archive: missing payload_digest")?
                .to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::json_compat::parse_json;

    /// SYNTHETIC three-page document with page markers — the shape `webfold_capture` emits.
    const DOC: &str = "\
<!-- page 1 -->
# Getting Started

Install the headset and update the firmware first.
<!-- page 2 -->
## Bluetooth Pairing

Pair the left cup with your phone using the Bluetooth button.
<!-- page 3 -->
## Charging

The USB-C port charges the battery in two hours.
";

    /// Byte range of the pairing sentence, relative to its own section.
    fn pairing_sentence(tree: &DocTree, hit: &TreeHit) -> (usize, usize) {
        const SENTENCE: &str = "Pair the left cup with your phone using the Bluetooth button.";
        let section = tree.section_text(hit.node_id);
        let offset = section.find(SENTENCE).expect("sentence is in the section");
        (offset, offset + SENTENCE.len())
    }

    fn tree() -> DocTree {
        DocTree::from_markdown(DOC)
    }

    /// The top hit for a question about pairing.
    ///
    /// `trigger_pages: 1` because this document is three pages: under the default 5-page
    /// trigger `tree_optimize::should_expand` correctly declines to descend and hands back the
    /// whole `Getting Started` section. Lowering the trigger is what makes the walk reach the
    /// leaf, so that is what this test exercises.
    fn top_hit() -> TreeHit {
        tree()
            .search(
                "pair the left cup with your phone",
                crate::memory::doctree::WalkParams {
                    trigger_pages: 1,
                    ..crate::memory::doctree::WalkParams::default()
                },
            )
            .into_iter()
            .next()
            .expect("the pairing section must be the top hit")
    }

    #[test]
    fn end_to_end_citation_verifies_and_detects_a_single_changed_character() {
        // SYNTHETIC document. Build a tree, search, cite the top hit, verify.
        let tree = tree();
        let hit = top_hit();
        assert_eq!(hit.title, "Bluetooth Pairing");

        let source = SourceInfo::new("syn-doc-1").with_archive(ArchiveRef {
            warc_file: "syn.warc.gz".to_string(),
            record_id: "rec-0007".to_string(),
            offset: 4096,
            length: 512,
            payload_digest: "deadbeef".to_string(),
        });
        // Quote the sentence, not the whole section.
        let citation =
            cite_from_tree_hit(&tree, &hit, &source, Some(pairing_sentence(&tree, &hit)))
                .expect("a clean range cites");

        assert_eq!(citation.source_id, "syn-doc-1");
        assert_eq!(citation.heading_path, vec!["Getting Started"]);
        assert_eq!(citation.page_range, Some((2, 2)));
        assert_eq!(
            &DOC[citation.byte_range.0..citation.byte_range.1],
            citation.quote,
            "the citation's byte range must slice the quote exactly"
        );
        assert_eq!(citation.quote_sha, quote_digest(&citation.quote));
        assert_eq!(
            citation.archive.as_ref().map(|a| a.record_id.as_str()),
            Some("rec-0007")
        );

        // It verifies against the source it was built from.
        assert_eq!(verify(&citation, DOC), Ok(()));

        // Mutate ONE character inside the quoted span and it must stop verifying.
        let at = citation.byte_range.0 + "Pair the left cup".len();
        let mut tampered = DOC.to_string();
        tampered.replace_range(at..at + 1, "X");
        let err = verify(&citation, &tampered).expect_err("one changed character must fail");
        assert!(
            matches!(err, CitationError::TextMismatch { .. }),
            "expected a text mismatch, got {err:?}"
        );
    }

    #[test]
    fn a_citation_from_a_different_source_fails_verification() {
        let other = "<!-- page 1 -->\n# Getting Started\n\nA completely different document about billing.\n";
        let citation = cite_range(
            other,
            &SourceInfo::new("other-doc"),
            (
                other.find("billing").expect("term present"),
                other.len() - 1,
            ),
            Vec::new(),
        )
        .expect("a clean range cites");
        assert_eq!(
            verify(&citation, other),
            Ok(()),
            "verifies against its own source"
        );

        let err = verify(&citation, DOC).expect_err("must not verify against another document");
        assert!(
            matches!(err, CitationError::TextMismatch { .. }),
            "expected a text mismatch, got {err:?}"
        );
    }

    #[test]
    fn page_range_must_agree_with_the_page_markers() {
        let hit = top_hit();
        let tree = tree();
        let mut citation = cite_from_tree_hit(
            &tree,
            &hit,
            &SourceInfo::new("d"),
            Some(pairing_sentence(&tree, &hit)),
        )
        .expect("a clean range cites");
        assert_eq!(
            citation.page_range,
            Some((2, 2)),
            "the sentence is wholly on page 2"
        );
        assert_eq!(verify(&citation, DOC), Ok(()));
        // Claim the wrong page and it must be caught by the markers, not by the text.
        citation.page_range = Some((7, 7));
        let err = verify(&citation, DOC).expect_err("wrong page range must fail");
        assert_eq!(
            err,
            CitationError::PageRangeMismatch {
                claimed: (7, 7),
                actual: (2, 2),
            }
        );
    }

    #[test]
    fn a_tampered_quote_digest_is_caught() {
        let hit = top_hit();
        let tree = tree();
        let mut citation = cite_from_tree_hit(&tree, &hit, &SourceInfo::new("d"), Some((0, 8)))
            .expect("a clean range cites");
        citation.quote_sha = "0000000000000000".to_string();
        let err = verify(&citation, DOC).expect_err("a forged digest must fail");
        assert!(
            matches!(err, CitationError::DigestMismatch { .. }),
            "expected a digest mismatch, got {err:?}"
        );
    }

    #[test]
    fn ranges_off_a_char_boundary_are_rejected() {
        // "…" is 3 bytes; an offset in the middle of it is not a boundary.
        let text = "héllo wörld";
        let err = cite_range(text, &SourceInfo::new("d"), (2, text.len()), Vec::new())
            .expect_err("offset 2 is inside the two-byte é");
        assert!(
            matches!(err, CitationError::NotCharBoundary { offset: 2 }),
            "expected a boundary error, got {err:?}"
        );
        assert_eq!(
            cite_range(text, &SourceInfo::new("d"), (0, text.len()), Vec::new())
                .expect("the full-text range is on a boundary")
                .quote,
            text
        );
    }

    #[test]
    fn out_of_bounds_and_empty_ranges_are_rejected() {
        let err = cite_range(DOC, &SourceInfo::new("d"), (10, 5), Vec::new())
            .expect_err("a backwards range is not a quote");
        assert_eq!(err, CitationError::EmptyQuote);
        let err = cite_range(DOC, &SourceInfo::new("d"), (0, DOC.len() + 10), Vec::new())
            .expect_err("a range past the end is rejected");
        assert!(
            matches!(err, CitationError::RangeOutOfBounds { .. }),
            "{err:?}"
        );
    }

    /// A section's byte range runs up to the NEXT section's heading line, so it includes the
    /// `<!-- page N -->` line that opens the next page. Quoting the whole section therefore
    /// spans into that page, and the citation says so — which is why the page range is derived
    /// from the quote's own bytes rather than copied from the tree hit.
    #[test]
    fn a_whole_section_quote_spans_the_trailing_page_marker() {
        let hit = top_hit();
        let tree = tree();
        let section = tree.section_text(hit.node_id);
        assert!(
            section.trim_end().ends_with("<!-- page 3 -->"),
            "the section's bytes run past the sentence into the next page's marker line"
        );
        assert!(section.contains("Pair the left cup"));
        let citation = cite_from_tree_hit(&tree, &hit, &SourceInfo::new("d"), None)
            .expect("a clean range cites");
        assert_eq!(citation.quote, section);
        // The node's own page span is 2..2, but the quoted bytes run to the page-3 marker.
        assert_eq!(
            hit.page_range,
            crate::memory::doctree::PageRange { start: 2, end: 2 }
        );
        assert_eq!(citation.page_range, Some((2, 3)));
        assert_eq!(verify(&citation, DOC), Ok(()));
    }

    #[test]
    fn citation_json_round_trips_through_the_crate_json_layer() {
        let hit = top_hit();
        let tree = tree();
        let citation = cite_from_tree_hit(
            &tree,
            &hit,
            &SourceInfo::new("syn-doc-1").with_archive(ArchiveRef {
                warc_file: "syn.warc.gz".to_string(),
                record_id: "rec-0007".to_string(),
                offset: 4096,
                length: 512,
                payload_digest: "deadbeef".to_string(),
            }),
            Some(pairing_sentence(&tree, &hit)),
        )
        .expect("a clean range cites");

        let text = citation.to_json_string();
        let parsed = parse_json::<SyntaxTerm>(&text).expect("valid JSON");
        let back = Citation::from_json(&parsed).expect("parses back");
        assert_eq!(back, citation);
        assert_eq!(
            verify(&back, DOC),
            Ok(()),
            "a round-tripped citation still verifies"
        );

        // A citation with no archive and no pages round-trips too.
        let plain =
            cite_range("just some text", &SourceInfo::new("d"), (0, 4), vec![]).expect("cites");
        assert_eq!(plain.page_range, None);
        let text = plain.to_json_string();
        let back = Citation::from_json(&parse_json::<SyntaxTerm>(&text).expect("valid JSON"))
            .expect("parses");
        assert_eq!(back, plain);
    }

    #[test]
    fn missing_json_fields_are_reported_by_name() {
        let err = Citation::from_json(&SyntaxTerm::Bu(vec![("quote".into(), jstr("x"))]))
            .expect_err("source_id is required");
        assert!(err.contains("source_id"), "{err}");
    }

    /// END TO END on the document path — the ask-a-PDF-and-get-an-exact-citation flow.
    ///
    /// Same four seams as the memory test, but over a `DocTree`: search, take the winning
    /// section, extract the answering sentence from it with its coordinates, cite that exact
    /// span, and verify the citation against the whole document. This is the pair that had
    /// never been exercised together — `cite_from_tree_hit` on one side,
    /// `answer_span_in_passage` on the other — even though both are needed to answer a
    /// question about a document.
    ///
    /// SYNTHETIC three-page marked document.
    #[test]
    fn document_hit_to_answer_span_to_verified_citation() {
        let tree = DocTree::from_markdown(DOC);
        // A narrow question, on purpose. The answerer ranks by overlap-over-length, so a
        // vague question would legitimately pick the shorter of two matching sentences and
        // this test would be asserting a coin flip.
        let question = "which button pairs the cup with the phone";
        let hit = tree
            .search(
                question,
                crate::memory::doctree::WalkParams {
                    trigger_pages: 1,
                    ..crate::memory::doctree::WalkParams::default()
                },
            )
            .into_iter()
            .next()
            .expect("a hit");

        // 1. Extract the answering sentence from the hit's own section, with coordinates
        //    RELATIVE TO THE SECTION.
        let section = tree.section_text(hit.node_id);
        let span = crate::memory::qa::answer_span_in_passage(question, section).expect("an answer");
        assert_eq!(&section[span.byte_range.0..span.byte_range.1], span.answer);
        assert_eq!(
            span.answer, "Pair the left cup with your phone using the Bluetooth button",
            "the answer must be the retrieved section's own sentence, without the heading line \
             that would otherwise be quoted along with it"
        );
        assert_eq!(span.record_id, None, "a passage span carries no record id");

        // 2. Cite that span. cite_from_tree_hit converts section-relative to absolute.
        let source = SourceInfo::new("syn-guide").with_archive(ArchiveRef {
            warc_file: "guide.warc.gz".to_string(),
            record_id: "rec-0011".to_string(),
            offset: 1024,
            length: 256,
            payload_digest: "cafebabe".to_string(),
        });
        let citation = cite_from_tree_hit(&tree, &hit, &source, Some(span.byte_range))
            .expect("a clean range cites");
        assert_eq!(
            citation.quote, span.answer,
            "the citation is the answer, verbatim"
        );

        // 3. The absolute range slices the DOCUMENT, and the citation verifies against it.
        let (start, end) = citation.byte_range;
        assert!(
            start >= hit.byte_range.0 && end <= hit.byte_range.1,
            "absolute, not relative"
        );
        assert_eq!(&DOC[start..end], citation.quote);
        assert_eq!(verify(&citation, DOC), Ok(()));
        assert_eq!(
            citation.page_range,
            Some((2, 2)),
            "the answer sits on page 2"
        );
        assert_eq!(citation.heading_path, vec!["Getting Started"]);

        // 4. The archive pointer rode through, and one edited character breaks it.
        let archive = citation.archive.clone().expect("archive pointer");
        assert_eq!(archive.record_id, "rec-0011");
        assert_eq!(archive.offset, 1024);
        let at = start + 3;
        let mut edited = DOC.to_string();
        edited.replace_range(at..at + 1, "Z");
        assert!(
            matches!(
                verify(&citation, &edited),
                Err(CitationError::TextMismatch { .. })
            ),
            "one changed character must break the citation"
        );
    }

    /// END TO END on the memory path — the claim this module exists to serve, and the thing
    /// the audit said was missing: a hit names its own origin, the answer keeps its
    /// coordinates, and the citation verifies against the source text. No second
    /// `store.record(hit.id)` lookup, and no fuzzy re-find of the answer in the source.
    ///
    /// SYNTHETIC records.
    #[test]
    fn memory_hit_to_verified_citation_without_a_second_lookup() {
        const SOURCE: &str = "Alice leads the payments team in Berlin. The ledger reconciles nightly. Bob audits it.";
        let record = crate::memory::MemoryRecord::from_text_with_raw(
            0,
            1,
            4,
            Some("D3:4".to_string()),
            false,
            SOURCE,
            SOURCE,
        )
        .with_metadata("source", "loader-a")
        .with_metadata("kind", "turn");
        let store = crate::memory::MemoryStore::from_records(vec![record]);
        let question = "Who leads the payments team?";
        let hits = store.search(
            &crate::memory::access::QueryContext::from_launch_env(),
            question,
            1,
            3,
            &crate::memory::FusionModel::default(),
        );
        assert!(!hits.is_empty());

        // 1. The hit carries its own origin and metadata.
        let hit = &hits[0];
        assert_eq!(hit.source_id.as_deref(), Some("D3:4"));
        assert_eq!(hit.metadata_get("source"), Some("loader-a"));

        // 2. The extractive answer keeps its coordinates inside the source text.
        let span = crate::memory::qa::answer_span(question, &hits, &store).expect("an answer");
        let record = store
            .record(span.record_id.expect("record id"))
            .expect("record");
        let raw = record.raw_payload().expect("raw payload preserved");
        assert_eq!(&raw[span.byte_range.0..span.byte_range.1], span.answer);
        assert!(span.answer.contains("payments team"));

        // 3. Cite it — and it verifies against the source, exactly.
        let source = SourceInfo::new(hit.source_id.clone().expect("source id from the hit"));
        let citation = cite_range(raw, &source, span.byte_range, vec!["Session 1".to_string()])
            .expect("a clean range cites");
        assert_eq!(
            citation.quote, span.answer,
            "the citation is the answer, verbatim"
        );
        assert_eq!(
            citation.source_id, "D3:4",
            "named from the hit, not from a second lookup"
        );
        assert_eq!(
            citation.page_range, None,
            "a memory record has no page markers"
        );
        assert_eq!(verify(&citation, raw), Ok(()));

        // 4. One changed character in the source breaks the citation.
        let at = citation.byte_range.0 + 2;
        let mut edited = raw.to_string();
        edited.replace_range(at..at + 1, "X");
        assert!(
            matches!(
                verify(&citation, &edited),
                Err(CitationError::TextMismatch { .. })
            ),
            "the citation must fail as soon as the source stops saying this"
        );
    }

    #[test]
    fn markerless_documents_cite_page_one() {
        let text = "no markers here at all";
        let citation = cite_range(text, &SourceInfo::new("d"), (0, 9), Vec::new()).expect("cites");
        assert_eq!(citation.page_range, None);
        assert_eq!(verify(&citation, text), Ok(()));
    }
}

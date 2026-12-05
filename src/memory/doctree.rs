//! `doctree` — a PageIndex-shaped document tree: hierarchical sections with page and
//! byte references, a vectorless BM25 index, and a top-down beam walk for retrieval.
//!
//! Adopted from `github.com/VectifyAI/PageIndex` (MIT, 2026-08) but **vectorless and
//! LLM-free**: PageIndex OSS asks an LLM to propose a section tree and answers queries by
//! walking it; this module derives the tree deterministically from heading structure and
//! scores the walk with BM25 over hashtrinity `Table`s. No network, no model, no vector store
//! — the whole path is `wirefold::Table` + closed-form extractive summaries from
//! [`crate::memory::pyramid`].
//!
//! ## Input contract
//!
//! A markdown-ish string with optional page markers of the exact form `<!-- page N -->` (N is
//! 1-based — the form `superdocuments`' `graph.to_markdown` and its OCR path emit). A document
//! without markers is treated as a single page.
//!
//! Heading detection is **pluggable** ([`HeadingDetector`]) because native PDF text has no `#`
//! markup:
//!
//! - [`MarkdownAtx`] — `#`..`######` lines.
//! - [`NumberedOutline`] — `1. Title`, `1.2 Title`, `Chapter N`, `Section N`, `Article N`,
//!   and short ALL-CAPS lines. Depth from the dotted-component count.
//! - [`TitleCaseOutline`] — short title-case lines with no sentence punctuation (what most
//!   real PDF text layers look like once the numbering is stripped).
//!
//! ## Output
//!
//! [`DocTree`] holds parent-linked [`DocNode`]s: `{id, parent, children, title, depth, summary,
//! page_range, byte_range, text_range}`. `byte_range` is inclusive-exclusive over the input, so
//! `&input[byte_range.0..byte_range.1]` is exactly the section text. The root is the document;
//! text before the first heading becomes a `Preamble` child.
//!
//! ## Retrieval
//!
//! [`DocTree::search`] walks the tree with a beam, using
//! [`crate::memory::tree_optimize::should_expand`] / [`should_merge`] to decide whether to descend
//! into an internal node or return it whole. Only the frontier is scored, so the number of
//! [`TreeHit::visited_nodes`] reported by [`DocTree::search_trace`] is sublinear in the node
//! count on wide documents.
//!
//! ## Export
//!
//! [`DocTree::to_pageindex_json`] emits the PageIndex OSS node shape (`structure`, `title`,
//! `node_id`, `start_index`, `end_index`, `summary`, `nodes[]`) through
//! `wirefold::codec::syntax` — never `serde_json`.

use crate::memory::pyramid::{Pyramid, LEVELS};
use crate::memory::tree_optimize::{
    should_expand, should_merge, Cost, DEFAULT_ROUTING_COST, DEFAULT_TRIGGER_PAGES,
};
use wirefold::codec::syntax::{render_surface, Atom, Surface, SyntaxTerm};
use wirefold::Table;

use std::fmt::Write as _;

// ── tuning ─────────────────────────────────────────────────────────────────────────────────────

/// Term-frequency weight for a node's title terms. Titles are the strongest retrieval signal
/// in a section tree, and the only one a reader sees without descending.
pub const TITLE_WEIGHT: i64 = 3;
/// Weight for summary terms (the pyramid view). Below the title, above the raw body.
pub const SUMMARY_WEIGHT: i64 = 2;
/// Summary width in terms — pyramid level 8 (the survey level `PyramidStore` also defaults to).
pub const SUMMARY_TERMS: usize = LEVELS[2];
/// BM25 term-frequency saturation.
pub const BM25_K1: f64 = bm25::K1;
/// BM25 length normalisation.
pub const BM25_B: f64 = bm25::B;
/// Score multiplier applied to a node that has already been expanded, when it is re-queued so
/// that a match in its own (non-child) text can still surface as a hit below its children.
pub const PARENT_SELF_PENALTY: f64 = 0.5;
/// Longest line [`NumberedOutline`] will call a heading. Anything longer is body text.
pub const OUTLINE_MAX_HEADING_CHARS: usize = 120;

// ── headings ──────────────────────────────────────────────────────────────────────────────────

/// One detected heading: the line it sits on, its hierarchy level (1-based), and its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Heading {
    /// Byte offset of the first character of the heading line.
    pub line_start: usize,
    /// Byte offset one past the heading line's trailing newline (exclusive).
    pub line_end: usize,
    /// 0-based line index.
    pub line: usize,
    /// Hierarchy level, 1-based. In Markdown, the number of `#`. In a numbered outline, the
    /// number of dotted components (`1.2.3` → 3).
    pub level: u8,
    /// Heading text with markup and numbering stripped.
    pub title: String,
}

/// Pluggable heading detection. Implementations scan lines and return headings in document
/// order; the builder owns everything else (nesting, page/byte ranges, summaries, index).
pub trait HeadingDetector: Send + Sync {
    /// Detect headings in `text`. Offsets are byte offsets into `text`.
    fn detect(&self, text: &str) -> Vec<Heading>;
    /// Short name for diagnostics / the demo binary.
    fn name(&self) -> &'static str;
}

/// `#`-style ATX headings, the markdown case. Leading whitespace up to 3 spaces is allowed
/// (CommonMark), `#`..`######` sets the level, and the closing `#` run is stripped.
#[derive(Clone, Copy, Debug, Default)]
pub struct MarkdownAtx;

impl HeadingDetector for MarkdownAtx {
    fn detect(&self, text: &str) -> Vec<Heading> {
        let mut out = Vec::new();
        for (idx, (line, start, end)) in LineIter::new(text).enumerate() {
            let trimmed = line.trim_start_matches(' ');
            if trimmed.len() == line.len() && line.starts_with(' ') {
                // 4+ leading spaces is an indented code block, not a heading.
                let indent = line.len() - trimmed.len();
                if indent >= 4 {
                    continue;
                }
            }
            let hashes = trimmed.chars().take_while(|c| *c == '#').count();
            if hashes == 0 || hashes > 6 {
                continue;
            }
            let after = &trimmed[hashes..];
            // ATX requires a space after the run (so `#tag` is not a heading).
            if !after.starts_with(' ') {
                continue;
            }
            let title = after.trim().trim_end_matches('#').trim();
            if title.is_empty() {
                continue;
            }
            out.push(Heading {
                line_start: start,
                line_end: end,
                line: idx,
                level: hashes as u8,
                title: title.to_string(),
            });
        }
        out
    }

    fn name(&self) -> &'static str {
        "markdown-atx"
    }
}

/// Numbered outline for plain PDF text: `1. Title`, `1.2 Title`, `1.2.3 Title`,
/// `Chapter N`, `Section N`, `Article N`, `Part N`, `Appendix N`, and short ALL-CAPS lines.
/// Depth comes from the number of dotted components (capped at 6); the word forms are depth 1.
///
/// Guards that keep it out of body text: a length limit ([`OUTLINE_MAX_HEADING_CHARS`]), no
/// sentence-ending punctuation on the title, and an ALL-CAPS word budget. A line that is
/// merely a number (`1.`) is not a heading.
#[derive(Clone, Copy, Debug, Default)]
pub struct NumberedOutline;

impl HeadingDetector for NumberedOutline {
    fn detect(&self, text: &str) -> Vec<Heading> {
        let mut out = Vec::new();
        for (idx, (line, start, end)) in LineIter::new(text).enumerate() {
            let t = line.trim();
            if t.is_empty() || t.chars().count() > OUTLINE_MAX_HEADING_CHARS {
                continue;
            }
            if let Some(level) = numbered_level(t) {
                out.push(Heading {
                    line_start: start,
                    line_end: end,
                    line: idx,
                    level,
                    title: strip_number(t),
                });
                continue;
            }
            if let Some(level) = word_number_level(t) {
                let title = word_form_title(t);
                out.push(Heading {
                    line_start: start,
                    line_end: end,
                    line: idx,
                    level,
                    title: title.to_string(),
                });
                continue;
            }
            if is_caps_heading(t) {
                out.push(Heading {
                    line_start: start,
                    line_end: end,
                    line: idx,
                    level: 1,
                    title: t.to_string(),
                });
            }
        }
        out
    }

    fn name(&self) -> &'static str {
        "numbered-outline"
    }
}

/// Short title-case lines with no sentence punctuation — the shape most real PDF text layers
/// produce once the numbering has been flattened ("About the voice guidance"). Depth 1.
///
/// Guards: length limit, at least two words, no trailing `.`/`,`/`;`/`:`/`?`, and the line must
/// not be ALL-CAPS (that is [`NumberedOutline`]'s job). Pure page furniture ("- 12 -") is
/// rejected by the word rule.
#[derive(Clone, Copy, Debug, Default)]
pub struct TitleCaseOutline;

impl HeadingDetector for TitleCaseOutline {
    fn detect(&self, text: &str) -> Vec<Heading> {
        let mut out = Vec::new();
        let mut previous = "";
        for (idx, (line, start, end)) in LineIter::new(text).enumerate() {
            let t = line.trim();
            if is_title_case_heading(t, previous.trim().is_empty()) {
                out.push(Heading {
                    line_start: start,
                    line_end: end,
                    line: idx,
                    level: 1,
                    title: t.to_string(),
                });
            }
            previous = line;
        }
        out
    }

    fn name(&self) -> &'static str {
        "title-case-outline"
    }
}

fn is_caps_heading(t: &str) -> bool {
    let alpha: Vec<char> = t.chars().filter(|c| c.is_alphabetic()).collect();
    if alpha.len() < 3 || alpha.len() > 60 {
        return false;
    }
    if !alpha.iter().all(|c| c.is_uppercase()) {
        return false;
    }
    // A heading does not end a sentence.
    if t.ends_with('.') {
        return false;
    }
    t.split_whitespace().count() <= 12 && t.chars().count() <= OUTLINE_MAX_HEADING_CHARS
}

fn is_title_case_heading(t: &str, after_blank_line: bool) -> bool {
    let chars: Vec<char> = t.chars().collect();
    if chars.len() < 4 || chars.len() > OUTLINE_MAX_HEADING_CHARS {
        return false;
    }
    // A heading does not end a sentence. OCR text often drops the final period, so this is a
    // filter, not the whole test.
    if matches!(chars[chars.len() - 1], '.' | ',' | ';' | ':' | '?' | '!') {
        return false;
    }
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.len() < 2 || words.len() > 14 {
        return false;
    }
    let letters: Vec<char> = chars
        .iter()
        .copied()
        .filter(|c| c.is_alphabetic())
        .collect();
    if letters.is_empty() || letters.iter().all(|c| c.is_uppercase()) {
        return false;
    }
    if !words[0]
        .chars()
        .find(|c| c.is_alphabetic())
        .is_some_and(char::is_uppercase)
    {
        return false;
    }
    let capitalised = words
        .iter()
        .filter(|w| {
            w.chars()
                .find(|c| c.is_alphabetic())
                .is_some_and(char::is_uppercase)
        })
        .count();
    // Either the line is mostly Title Case ("Location and Function of Parts"), or it opens a
    // paragraph ("About the voice guidance") — the two shapes real headings take once numbering
    // has been stripped from a PDF text layer.
    capitalised * 2 >= words.len() || after_blank_line
}

/// `1. Title` `1.2 Title` `1.2.3 Title` -> level = dotted-component count (1..=6).
///
/// A bare run of four or more digits with no dot (`2019 was a long year`) is treated as body
/// text, not a section number.
fn numbered_level(t: &str) -> Option<u8> {
    let bytes = t.as_bytes();
    let mut i = 0usize;
    let mut level = 0u8;
    let mut saw_dot = false;
    loop {
        let digit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let digits = i - digit_start;
        if digits == 0 || level >= 6 {
            return None;
        }
        if !saw_dot && digits > 3 {
            return None;
        }
        level += 1;
        if i < bytes.len() && bytes[i] == b'.' {
            saw_dot = true;
            // A dot must be followed by another component (`1.2`); `1. Title` ends here.
            if bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                i += 1;
                continue;
            }
            i += 1;
        }
        // The number must be followed by whitespace and then a title.
        if i >= bytes.len() || !bytes[i].is_ascii_whitespace() {
            return None;
        }
        break;
    }
    if t[i..].trim().is_empty() {
        return None;
    }
    Some(level)
}

/// `Chapter 3: Title` / `Section 2.1` / `Article IV` → level 1.
fn word_number_level(t: &str) -> Option<u8> {
    let mut words = t.split_whitespace();
    let first = words.next()?;
    let lower = first.to_lowercase();
    let rest: String = words.collect::<Vec<_>>().join(" ");
    let rest = rest.trim();
    let base = lower.trim_end_matches([':', '.']);
    if !matches!(
        base,
        "chapter" | "section" | "article" | "part" | "appendix"
    ) {
        return None;
    }
    // A title (or at least a number) must follow — a bare "Chapter" is body text.
    let rest = rest.trim_start_matches([':', '.']).trim();
    if rest.is_empty() {
        return None;
    }
    Some(1)
}

/// `CHAPTER 2 METHOD` -> `METHOD`; `Section 3.1 Results` -> `Results`. Drops the section word
/// and the number after it; falls back to the raw remainder when that leaves nothing.
fn word_form_title(t: &str) -> String {
    let rest = t.split_whitespace().skip(1).collect::<Vec<_>>().join(" ");
    let trimmed = rest.trim_start_matches([':', '.', ' ']).trim();
    let without_number = trimmed.trim_start_matches(|c: char| c.is_ascii_digit() || c == '.');
    let candidate = without_number.trim();
    if candidate.is_empty() {
        trimmed.to_string()
    } else {
        candidate.to_string()
    }
}

fn strip_number(t: &str) -> String {
    let mut out = String::new();
    for c in t.chars() {
        if c.is_ascii_digit() || c == '.' {
            continue;
        }
        out.push(c);
    }
    let cleaned = out.trim().trim_start_matches('-').trim();
    cleaned.to_string()
}

// ── line iteration ────────────────────────────────────────────────────────────────────────────

/// Byte-exact line iterator yielding `(line_without_newline, start, end_exclusive_of_newline)`.
struct LineIter<'a> {
    text: &'a str,
    offset: usize,
    done: bool,
}

/// Byte span of one line, newline excluded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LineSpan {
    start: usize,
    end: usize,
}

impl<'a> LineIter<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            offset: 0,
            done: false,
        }
    }
}

impl<'a> Iterator for LineIter<'a> {
    /// `(line_without_newline, start, end_exclusive_of_newline)`
    type Item = (&'a str, usize, usize);

    fn next(&mut self) -> Option<Self::Item> {
        if self.done || self.offset >= self.text.len() {
            self.done = true;
            return None;
        }
        let start = self.offset;
        let (line, consumed) = match self.text[start..].find('\n') {
            Some(nl) => (&self.text[start..start + nl], nl + 1),
            None => (&self.text[start..], self.text.len() - start),
        };
        self.offset = start + consumed;
        Some((line, start, start + line.len()))
    }
}

// ── page markers ──────────────────────────────────────────────────────────────────────────────

/// A `<!-- page N -->` marker at a byte offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageMarker {
    /// Byte offset of the `<!--` token.
    pub offset: usize,
    /// The 1-based page number.
    pub page: usize,
}

/// Find every `<!-- page N -->` marker. Markers are returned in document order and are
/// **not** re-sorted or de-duplicated: out-of-order or repeated markers are the caller's
/// input to be preserved, not silently repaired.
#[must_use]
pub fn page_markers(text: &str) -> Vec<PageMarker> {
    const OPEN: &str = "<!-- page ";
    const CLOSE: &str = " -->";
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = text[cursor..].find(OPEN) {
        let start = cursor + rel;
        let after = start + OPEN.len();
        let Some(rel_close) = text[after..].find(CLOSE) else {
            break;
        };
        let digits = &text[after..after + rel_close];
        if let Ok(page) = digits.trim().parse::<usize>() {
            out.push(PageMarker {
                offset: start,
                page,
            });
        }
        cursor = after + rel_close + CLOSE.len();
    }
    out
}

/// Page-index lookup over a document's markers. Content at or after a marker belongs to that
/// marker's page; content before the first marker is page 1.
#[derive(Clone, Debug, Default)]
pub struct PageIndex {
    markers: Vec<PageMarker>,
}

impl PageIndex {
    /// Build the lookup from the markers of `text`.
    #[must_use]
    pub fn build(text: &str) -> Self {
        Self {
            markers: page_markers(text),
        }
    }

    /// The page in effect at byte `offset`.
    #[must_use]
    pub fn page_at(&self, offset: usize) -> usize {
        let mut page = 1;
        for marker in &self.markers {
            if marker.offset <= offset {
                page = marker.page;
            } else {
                break;
            }
        }
        page
    }

    /// Whether the document declared any page markers at all.
    #[must_use]
    pub fn has_markers(&self) -> bool {
        !self.markers.is_empty()
    }

    /// The markers, in document order.
    #[must_use]
    pub fn markers(&self) -> &[PageMarker] {
        &self.markers
    }
}

// ── the tree ──────────────────────────────────────────────────────────────────────────────────

/// Inclusive 1-based page span.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PageRange {
    /// First page.
    pub start: usize,
    /// Last page (inclusive).
    pub end: usize,
}

impl PageRange {
    /// Number of pages spanned (at least 1).
    #[must_use]
    pub fn len(&self) -> usize {
        if self.end < self.start {
            0
        } else {
            self.end - self.start + 1
        }
    }

    /// Whether the range covers no pages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The span union with `other` (used to roll children up into a parent).
    #[must_use]
    pub fn union(self, other: PageRange) -> PageRange {
        PageRange {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

/// One section of the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocNode {
    /// Dense id, assigned in document order; id 0 is always the root.
    pub id: usize,
    /// Parent id; `None` for the root only.
    pub parent: Option<usize>,
    /// Child ids, in document order.
    pub children: Vec<usize>,
    /// Heading text (or `Document` / `Preamble` for the root and the preamble node).
    pub title: String,
    /// 0 for the root, 1 for a top-level section, and so on.
    pub depth: usize,
    /// Closed-form extractive summary (pyramid view of the section text).
    pub summary: String,
    /// Inclusive 1-based page span, from the `<!-- page N -->` markers.
    pub page_range: PageRange,
    /// Byte span into the source string; slicing `source[start..end]` gives the section text.
    pub byte_range: (usize, usize),
    /// Line span (0-based, inclusive start, exclusive end) covering the section.
    pub text_range: (usize, usize),
    /// Pages in this node's whole subtree (precomputed; the walk's cost argument reads this).
    pub subtree_pages: u64,
}

impl DocNode {
    /// Whether this node has no children.
    #[must_use]
    pub fn is_leaf(&self) -> bool {
        self.children.is_empty()
    }
}

/// Why a PageIndex tree could not be imported.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PageIndexImportError {
    /// The text is not JSON (hashtrinity's parse message, verbatim).
    Json(String),
    /// It parsed, but held no node objects to read.
    NoNodes,
}

impl std::fmt::Display for PageIndexImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Json(msg) => write!(f, "pageindex tree is not valid JSON: {msg}"),
            Self::NoNodes => write!(f, "pageindex tree contains no nodes"),
        }
    }
}

impl std::error::Error for PageIndexImportError {}

/// A hierarchical document tree plus its BM25 index.
#[derive(Clone, Debug)]
pub struct DocTree {
    nodes: Vec<DocNode>,
    source: String,
    detector: &'static str,
    index: DocIndex,
}

/// BM25 over `title·3 + summary·2 + subtree`, with all counts held in hashtrinity `Table`s.
#[derive(Clone, Debug, Default)]
pub struct DocIndex {
    /// Weighted per-node term frequencies.
    terms: Vec<Table<String, i64>>,
    /// Document frequency per term (a node counts once if it holds the term at all).
    df: Table<String, i64>,
    /// Per-node body length in terms (BM25 length normalisation runs over the body field
    /// only — the title and summary weights must not penalise a short leaf).
    lengths: Vec<f64>,
    /// Mean body length per node.
    avg_len: f64,
    /// Number of indexed nodes (excluding the root, which is not a retrievable section).
    n_docs: i64,
}

impl DocTree {
    /// Build a tree from `text` using `detector`.
    #[must_use]
    pub fn build<D: HeadingDetector>(text: &str, detector: D) -> Self {
        let headings = detector.detect(text);
        let pages = PageIndex::build(text);
        // A page marker is document furniture, not content: an end page must not be read off a
        // trailing `<!-- page N -->` line that belongs to the *next* page.
        let lines: Vec<LineSpan> = LineIter::new(text)
            .map(|(_, start, end)| LineSpan { start, end })
            .collect();
        let line_count = lines.len();
        let last_content_line = |up_to: usize| -> usize {
            let mut idx = up_to.min(lines.len());
            while idx > 0 {
                idx -= 1;
                let line = lines[idx];
                let t = &text[line.start..line.end];
                if !t.trim().is_empty() && page_markers(t).is_empty() {
                    return idx;
                }
            }
            0
        };
        let end_page = |up_to: usize| -> usize {
            let idx = last_content_line(up_to);
            pages.page_at(lines.get(idx).map_or(0, |l| l.start))
        };
        let first_content_line = |up_to: usize| -> Option<usize> {
            (0..up_to.min(lines.len())).find(|&idx| {
                let t = &text[lines[idx].start..lines[idx].end];
                !t.trim().is_empty() && page_markers(t).is_empty()
            })
        };

        let mut nodes: Vec<DocNode> = Vec::with_capacity(headings.len() + 2);
        // Root is always id 0.
        nodes.push(DocNode {
            id: 0,
            parent: None,
            children: Vec::new(),
            title: "Document".to_string(),
            depth: 0,
            summary: String::new(),
            page_range: PageRange {
                start: pages.page_at(0),
                end: end_page(line_count),
            },
            byte_range: (0, text.len()),
            text_range: (0, line_count),
            subtree_pages: 1,
        });

        // Preamble: text before the first heading that has real content. Leading page markers
        // do not count as content, so a document that opens with `<!-- page 1 -->` has no
        // preamble.
        let first_body = headings.first().map(|h| h.line_start).unwrap_or(text.len());
        let preamble_lines = headings.first().map_or(line_count, |h| h.line);
        // No headings at all means the root already *is* the whole document — no preamble.
        let preamble_start = headings
            .first()
            .and_then(|_| first_content_line(preamble_lines))
            .map(|i| lines[i].start);
        if let Some(preamble_start) = preamble_start {
            let id = nodes.len();
            nodes.push(DocNode {
                id,
                parent: Some(0),
                children: Vec::new(),
                title: "Preamble".to_string(),
                depth: 1,
                summary: String::new(),
                page_range: PageRange {
                    start: pages.page_at(preamble_start),
                    end: end_page(preamble_lines),
                },
                byte_range: (preamble_start, first_body),
                text_range: (0, preamble_lines),
                subtree_pages: 1,
            });
            nodes[0].children.push(id);
        }

        // Sections, in document order. `stack` holds the open ancestor chain as
        // (level, node id) with strictly increasing levels.
        let mut stack: Vec<(u8, usize)> = Vec::new();
        for (i, heading) in headings.iter().enumerate() {
            while let Some(&(open_level, _)) = stack.last() {
                if open_level >= heading.level {
                    stack.pop();
                } else {
                    break;
                }
            }
            let parent = stack.last().map_or(0, |&(_, id)| id);
            let depth = stack.len() + 1;
            // A heading's section ends where the next heading at the same or shallower level
            // begins — i.e. at the first following heading that is not one of its descendants.
            let mut end = text.len();
            let mut end_line = line_count;
            for next in &headings[i + 1..] {
                if next.level <= heading.level {
                    end = next.line_start;
                    end_line = next.line;
                    break;
                }
            }
            let id = nodes.len();
            nodes.push(DocNode {
                id,
                parent: Some(parent),
                children: Vec::new(),
                title: heading.title.clone(),
                depth,
                summary: String::new(),
                page_range: PageRange {
                    start: pages.page_at(heading.line_start),
                    end: end_page(end_line),
                },
                byte_range: (heading.line_start, end),
                text_range: (heading.line, end_line),
                subtree_pages: 1,
            });
            nodes[parent].children.push(id);
            stack.push((heading.level, id));
        }

        let mut tree = Self {
            nodes,
            source: text.to_string(),
            detector: detector.name(),
            index: DocIndex::default(),
        };
        tree.finalise();
        tree
    }

    /// Join per-page text into the marked document form this module indexes.
    ///
    /// `pages[i]` becomes page `i + 1`. This is the exact shape `superdocuments`'
    /// `graph.to_markdown` emits, so a document has one spelling no matter which build
    /// path produced the tree.
    #[must_use]
    pub fn document_from_pages(pages: &[String]) -> String {
        let mut out = String::new();
        for (i, page) in pages.iter().enumerate() {
            out.push_str("<!-- page ");
            out.push_str(&(i + 1).to_string());
            out.push_str(" -->\n");
            out.push_str(page);
            if !page.ends_with('\n') {
                out.push('\n');
            }
        }
        out
    }

    /// Build a tree from a PageIndex OSS `tree.json` plus the document's per-page text.
    ///
    /// This is the arm that separates STRUCTURE quality from WALK quality: section
    /// boundaries, titles, summaries and page ranges come from PageIndex's own tree, while
    /// the BM25 index and the beam walk are ours. Everything we could otherwise get wrong —
    /// heading detection on unmarked PDF text — drops out of the comparison, so what is left
    /// measures the walk.
    ///
    /// `pages` is the per-page extracted text, `pages[i]` being page `i + 1`; it is joined
    /// with [`DocTree::document_from_pages`], so byte ranges and page markers are identical
    /// to every other build path. A node's text is its page range.
    ///
    /// Tolerated, never panicked on: a missing `node_id` (ids are assigned in document
    /// order), a missing or empty `nodes` array, `start_index`/`end_index` out of range
    /// (clamped into `1..=pages.len()`), inverted indices (read as the same span), a missing
    /// title, a missing summary (the extractive pyramid summary is computed instead), and a
    /// bare object where an array was expected (read as a one-node tree). A parent's page
    /// and byte spans are widened to cover its children: PageIndex trees are not strictly
    /// nested, and a span that excluded a child would make `section_text` lie.
    ///
    /// # Errors
    ///
    /// [`PageIndexImportError::Json`] when the text is not JSON, and
    /// [`PageIndexImportError::NoNodes`] when it parses but holds no node objects.
    pub fn from_pageindex_json(
        tree_json: &str,
        pages: &[String],
    ) -> Result<DocTree, PageIndexImportError> {
        use crate::memory::json_compat::TermExt;

        let term = wirefold::codec::syntax::parse_surface(
            wirefold::codec::syntax::Surface::Json,
            tree_json,
        )
        .map_err(|e| PageIndexImportError::Json(e.msg))?;
        let top: Vec<&SyntaxTerm> = match &term {
            SyntaxTerm::Fourth(items) => items.iter().collect(),
            // A bare object is a one-node tree, not an error.
            SyntaxTerm::Bu(_) => vec![&term],
            _ => return Err(PageIndexImportError::NoNodes),
        };
        if top.is_empty() {
            return Err(PageIndexImportError::NoNodes);
        }

        let document = Self::document_from_pages(pages);
        let page_count = pages.len();
        // Byte bounds of each page's content: `(start, end)` excluding its own marker line
        // and the marker line of the page after it. A page span then maps straight onto a
        // byte span, and a one-page node's text is exactly that page.
        let mut page_bounds: Vec<(usize, usize)> = Vec::with_capacity(page_count);
        {
            let mut cursor = 0usize;
            for page in pages {
                cursor += format!("<!-- page {} -->\n", page_bounds.len() + 1).len();
                let start = cursor;
                cursor += page.len() + usize::from(!page.ends_with('\n'));
                page_bounds.push((start, cursor));
            }
        }

        // Clamp a stated 1-based inclusive page range into what the document actually has.
        let clamp = |raw: Option<u64>| -> usize {
            match raw {
                None => 1,
                Some(v) => (v.max(1) as usize).min(page_count.max(1)),
            }
        };
        // 1-based inclusive page -> byte bounds of that page's content.
        let byte_span_of_pages = |start: usize, end: usize| -> (usize, usize) {
            if page_bounds.is_empty() {
                return (0, document.len());
            }
            let from = (start.max(1) - 1).min(page_bounds.len() - 1);
            let to = (end.max(1) - 1).min(page_bounds.len() - 1);
            (page_bounds[from].0, page_bounds[to].1)
        };

        let mut nodes: Vec<DocNode> = Vec::with_capacity(top.len() * 2);
        nodes.push(DocNode {
            id: 0,
            parent: None,
            children: Vec::new(),
            title: "Document".to_string(),
            depth: 0,
            summary: String::new(),
            page_range: PageRange {
                start: 1,
                end: page_count.max(1),
            },
            byte_range: (0, document.len()),
            text_range: (0, 0),
            subtree_pages: 1,
        });

        // Pre-order: a parent always gets a lower id than its children, which is what the
        // bottom-up `subtree_pages` sweep in `finalise` requires.
        fn import_node(
            node: &SyntaxTerm,
            parent: usize,
            depth: usize,
            nodes: &mut Vec<DocNode>,
            clamp: &dyn Fn(Option<u64>) -> usize,
            byte_span_of_pages: &dyn Fn(usize, usize) -> (usize, usize),
        ) {
            if !node.is_object() {
                return;
            }
            let mut start = clamp(node.get("start_index").and_then(SyntaxTerm::as_u64));
            // A node with only a `start_index` is a single page, not a span from 1.
            let mut end = node
                .get("end_index")
                .and_then(SyntaxTerm::as_u64)
                .map(|v| clamp(Some(v)))
                .unwrap_or(start);
            // An inverted range is a statement, not a crash: read it as the same span.
            if start > end {
                std::mem::swap(&mut start, &mut end);
            }
            let title = node
                .get("title")
                .and_then(SyntaxTerm::as_str)
                .filter(|t| !t.trim().is_empty())
                .unwrap_or("Untitled section")
                .to_string();
            let summary = node
                .get("summary")
                .and_then(SyntaxTerm::as_str)
                .unwrap_or_default()
                .to_string();
            let id = nodes.len();
            nodes.push(DocNode {
                id,
                parent: Some(parent),
                children: Vec::new(),
                title,
                depth,
                summary,
                page_range: PageRange { start, end },
                byte_range: byte_span_of_pages(start, end),
                text_range: (0, 0),
                subtree_pages: 1,
            });
            nodes[parent].children.push(id);
            if let Some(SyntaxTerm::Fourth(children)) = node.get("nodes") {
                for child in children {
                    import_node(child, id, depth + 1, nodes, clamp, byte_span_of_pages);
                }
            }
        }

        // `to_pageindex_json` wraps the tree in a single "Document" root node, while a real
        // PageIndex `tree.json` is a flat list of the document's own sections. Recognise our
        // own wrapper and hoist it, so export -> import -> export is stable and a dumped tree
        // reads back as the same sections rather than as one giant section.
        // `to_pageindex_json` wraps the tree in a single "Document" root node, while a real
        // PageIndex `tree.json` is a flat list of the document's own sections. Recognise our
        // own wrapper and hoist it, so export -> import -> export is stable and a dumped tree
        // reads back as the same sections rather than as one giant section.
        //
        // An EMPTY wrapper is still our own: a document whose detectors found no headings
        // exports as exactly that, and re-reading it must give back the root-only tree rather
        // than NoNodes — otherwise a dump/replay ablation silently degrades to the detector
        // path for that document, which is precisely what `tree_fallbacks` is there to catch.
        let recognised_wrapper = top.len() == 1
            && top[0]
                .get("title")
                .and_then(SyntaxTerm::as_str)
                .is_some_and(|t| t == "Document")
            && clamp(top[0].get("start_index").and_then(SyntaxTerm::as_u64)) == 1
            && clamp(top[0].get("end_index").and_then(SyntaxTerm::as_u64)) == page_count.max(1);
        let top: Vec<&SyntaxTerm> = if recognised_wrapper {
            match top[0].get("nodes") {
                Some(SyntaxTerm::Fourth(children)) => children.iter().collect(),
                _ => Vec::new(),
            }
        } else {
            top
        };

        for node in top {
            import_node(node, 0, 1, &mut nodes, &clamp, &byte_span_of_pages);
        }
        if nodes.len() == 1 && !recognised_wrapper {
            // Parsed fine, but nothing that was a node object: nothing to search.
            return Err(PageIndexImportError::NoNodes);
        }

        // Widen each parent over its children, both spans together.
        for id in (1..nodes.len()).rev() {
            for child in nodes[id].children.clone() {
                let child_range = nodes[child].page_range;
                let span = nodes[id].page_range;
                nodes[id].page_range = PageRange {
                    start: span.start.min(child_range.start),
                    end: span.end.max(child_range.end),
                };
                let (bs, be) = nodes[id].byte_range;
                let (cbs, cbe) = nodes[child].byte_range;
                nodes[id].byte_range = (bs.min(cbs), be.max(cbe));
            }
        }

        let mut tree = Self {
            nodes,
            source: document,
            detector: "pageindex-import",
            index: DocIndex::default(),
        };
        tree.finalise();
        Ok(tree)
    }

    /// Convenience: markdown with `#` headings.
    #[must_use]
    pub fn from_markdown(text: &str) -> Self {
        Self::build(text, MarkdownAtx)
    }

    /// Convenience: plain PDF text with numbering / CAPS / title-case outlines.
    #[must_use]
    pub fn from_pdf_text(text: &str) -> Self {
        Self::build(text, NumberedOutline)
    }

    /// Summaries, subtree page spans, and the BM25 index. Called once by [`DocTree::build`].
    fn finalise(&mut self) {
        // Summaries first — the index reads them.
        let summaries: Vec<String> = self
            .nodes
            .iter()
            .map(|node| {
                // A tree imported from PageIndex carries its own (LLM-written) summary;
                // keep it. Detected trees arrive with an empty summary and get this one.
                if node.depth == 0 || !node.summary.is_empty() {
                    return node.summary.clone();
                }
                let text = self.section_text(node.id);
                let pyramid = Pyramid::build(text);
                let view = pyramid.view(SUMMARY_TERMS);
                if view.is_empty() {
                    text.split_whitespace()
                        .take(8)
                        .collect::<Vec<_>>()
                        .join(" ")
                } else {
                    view
                }
            })
            .collect();

        // Subtree page spans, bottom-up. Ids are in document order so a parent always
        // precedes its children — a reverse sweep accumulates correctly. A node's `span` is
        // the pages it holds *itself* (those before its first child) plus its children's
        // spans: its `page_range` already covers the children's pages, so adding them again
        // would double-count and inflate the cost argument.
        let mut subtree_pages: Vec<u64> = vec![0; self.nodes.len()];
        for id in (0..self.nodes.len()).rev() {
            let node = &self.nodes[id];
            let residual = self.own_residual_pages(id);
            let mut pages = residual;
            for &child in &node.children {
                pages += subtree_pages[child];
            }
            subtree_pages[id] = pages.max(1);
        }

        for id in 0..self.nodes.len() {
            self.nodes[id].subtree_pages = subtree_pages[id];
            self.nodes[id].summary = summaries[id].clone();
        }

        // BM25 term table per node: title·3 + summary·2 + subtree body·1, PLUS the titles
        // and summaries of every descendant.
        //
        // The body term is already a subtree aggregate — a section's byte range covers its
        // children — but a title or a summary is not: those live on the child node alone. So
        // a term that appears ONLY in a deep leaf's summary scored zero on every ancestor,
        // the walk pruned the ancestors as irrelevant, and the leaf was unreachable however
        // well it matched. An internal node must score on its whole subtree's VOCABULARY, not
        // just its own page text. This is the indexing half of that fix; the walk half is
        // that a child scoring above zero is never pruned.
        let mut lead: Vec<Table<String, i64>> = Vec::with_capacity(self.nodes.len());
        let mut body_terms: Vec<Vec<String>> = Vec::with_capacity(self.nodes.len());
        let mut lengths: Vec<f64> = Vec::with_capacity(self.nodes.len());
        for id in 0..self.nodes.len() {
            let node = &self.nodes[id];
            let mut l: Table<String, i64> = Table::with_capacity(32);
            for term in crate::lex_bm25::lex_bm25_tokenize(&node.title) {
                l.add(term, TITLE_WEIGHT);
            }
            for term in crate::lex_bm25::lex_bm25_tokenize(&node.summary) {
                l.add(term, SUMMARY_WEIGHT);
            }
            // The body is the node's whole byte range, so an internal node's body terms are
            // the aggregate over its subtree.
            let body = self.section_text(id);
            lengths.push(crate::lex_bm25::lex_bm25_tokenize(&body).len() as f64);
            body_terms.push(crate::lex_bm25::lex_bm25_tokenize(&body));
            lead.push(l);
        }
        // Cumulative lead terms per subtree, bottom-up. Ids are in document order, so a
        // parent always precedes its children and a reverse sweep accumulates correctly.
        let mut cumulative: Vec<Table<String, i64>> = lead.clone();
        for id in (0..self.nodes.len()).rev() {
            for child in self.nodes[id].children.clone() {
                let child_terms: Vec<(String, i64)> = cumulative[child]
                    .iter()
                    .map(|(t, c)| (t.to_string(), *c))
                    .collect();
                for (term, count) in child_terms {
                    cumulative[id].add(term, count);
                }
            }
        }
        let mut terms: Vec<Table<String, i64>> = Vec::with_capacity(self.nodes.len());
        let mut df: Table<String, i64> = Table::with_capacity(1024);
        let mut total_len = 0f64;
        let mut n_docs = 0i64;
        for id in 0..self.nodes.len() {
            let mut tf: Table<String, i64> = Table::with_capacity(256);
            // Own + descendants' titles and summaries.
            let own_and_descendant_lead: Vec<(String, i64)> = cumulative[id]
                .iter()
                .map(|(t, c)| (t.to_string(), *c))
                .collect();
            for (term, count) in own_and_descendant_lead {
                tf.add(term, count);
            }
            for term in &body_terms[id] {
                tf.add(term.clone(), 1);
            }
            if self.nodes[id].depth > 0 {
                for (term, _) in tf.iter() {
                    df.add(term.clone(), 1);
                }
                total_len += lengths[id];
                n_docs += 1;
            }
            terms.push(tf);
        }
        let avg_len = if n_docs > 0 {
            total_len / n_docs as f64
        } else {
            1.0
        };
        self.index = DocIndex {
            terms,
            df,
            lengths,
            avg_len,
            n_docs,
        };
    }

/// Build a tree from an explicit node list — the structural arm of PageIndex, where
    /// the tree is over *our own* structure (repos, crates, document sections) rather than
    /// one document's headings.
    ///
    /// `nodes` must be in pre-order: a parent always gets a lower id than its children,
    /// which is what the bottom-up `subtree_pages` sweep in `finalise` requires. `parent`
    /// and `children` are taken from the caller; `id` is reassigned to the position in
    /// `nodes` so the two can never disagree. Node 0 is the root and must have
    /// `parent: None`.
    ///
    /// Every non-root node must carry a **non-empty** `summary`: `finalise` only computes
    /// an extractive summary for a node that arrives empty, and that computation reads
    /// `section_text`, which is empty for a tree with no `source`. This is the whole point
    /// of the structural arm — the summaries are computed once, deterministically, by
    /// whoever owns the structure (see `landscape_tree`), and the walk reads them.
    ///
    /// `source` may be empty; `section_text` then returns `""` for every node and BM25 runs
    /// on title + summary vocabulary alone, which is exactly the node contract PageIndex
    /// indexes. `page_range` is the node's own span in whatever unit the owner counts in
    /// (lines for `landscape_tree`), and it is what the cost laws read.
    #[must_use]
    pub fn from_structure(source: String, mut nodes: Vec<DocNode>) -> Self {
        for (id, node) in nodes.iter_mut().enumerate() {
            node.id = id;
        }
        let mut tree = Self {
            nodes,
            source,
            detector: "structure",
            index: DocIndex::default(),
        };
        tree.finalise();
        tree
    }

    /// The root node (id 0).
    #[must_use]
    pub fn root(&self) -> &DocNode {
        &self.nodes[0]
    }

    /// The node with `id`.
    #[must_use]
    pub fn node(&self, id: usize) -> Option<&DocNode> {
        self.nodes.get(id)
    }

    /// Every node, root first, in document order.
    #[must_use]
    pub fn nodes(&self) -> &[DocNode] {
        &self.nodes
    }

    /// Total node count (root included).
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Whether the tree has no nodes (never true after a build — the root always exists).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// The source text this tree was built from.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The heading detector's name, for run records.
    #[must_use]
    pub fn detector_name(&self) -> &'static str {
        self.detector
    }

    /// FNV-1a hashes of every term this tree can score (the document-frequency table's keys). A query none of whose
    /// terms is in this set cannot score a section here, which is what lets a service skip building the tree.
    #[must_use]
    pub fn vocabulary_hashes(&self) -> Vec<u64> {
        self.index
            .df
            .iter()
            .map(|(term, _)| term.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)))
            .collect()
    }

    /// Whether the document has sections below its root. A document without any is scored whole for every query.
    #[must_use]
    pub fn has_sections(&self) -> bool {
        !self.root().children.is_empty()
    }

    /// The exact section text for `id`: `&source[byte_range.0..byte_range.1]`.
    #[must_use]
    pub fn section_text(&self, id: usize) -> &str {
        match self.nodes.get(id) {
            Some(node) => {
                let (s, e) = node.byte_range;
                self.source.get(s..e).unwrap_or("")
            }
            None => "",
        }
    }

    /// Ancestor titles of `id`, outermost first, excluding the document root.
    #[must_use]
    pub fn heading_path(&self, id: usize) -> Vec<String> {
        let mut path = Vec::new();
        let mut cursor = self.nodes.get(id).and_then(|n| n.parent);
        while let Some(pid) = cursor {
            let Some(node) = self.nodes.get(pid) else {
                break;
            };
            if node.depth > 0 {
                path.push(node.title.clone());
            }
            cursor = node.parent;
        }
        path.reverse();
        path
    }

    /// BM25 score of `id` against pre-tokenised `terms`.
    #[must_use]
    pub fn score_node(&self, id: usize, terms: &[String]) -> f64 {
        self.index.score(id, terms)
    }

    /// Walk the tree for `query`, returning up to `params.max_hits` ranked hits.
    #[must_use]
    pub fn search(&self, query: &str, params: WalkParams) -> Vec<TreeHit> {
        self.search_trace(query, params).hits
    }

    /// Walk the tree for `query`, reporting nodes visited alongside the hits.
    ///
    /// Frontier discipline: score the root's children, keep the top `beam`, expand those,
    /// repeat. An internal node is descended into only when
    /// `tree_optimize::should_expand` says expanding is cheaper than collapsing it; when
    /// `should_merge` holds (the subtree span is no worse than the routing we'd pay anyway)
    /// the node is returned whole as a hit, which is what keeps deep-but-tiny subtrees cheap.
    ///
    /// Children that score zero are dropped from the frontier without being expanded: a
    /// section whose whole subtree contains no query term cannot be a hit, and *not descending
    /// into it* is what keeps the visit count far below the node count on a wide document.
    #[must_use]
    pub fn search_trace(&self, query: &str, params: WalkParams) -> WalkResult {
        let terms = crate::lex_bm25::lex_bm25_tokenize(query);
        let mut hits: Vec<TreeHit> = Vec::new();
        if self.nodes.len() <= 1 || terms.is_empty() || params.beam == 0 || params.max_hits == 0 {
            return WalkResult {
                hits,
                nodes_visited: 0,
                nodes_total: self.nodes.len(),
                collapsed_hits: 0,
            };
        }
        // A document with no sections at all (no headings) *is* the root: score it whole.
        if self.root().children.is_empty() {
            let score = self.score_node(0, &terms);
            hits.push(self.hit(0, score));
            return WalkResult {
                hits,
                nodes_visited: 1,
                nodes_total: self.nodes.len(),
                collapsed_hits: 0,
            };
        }
        let beam = params.beam.max(1);
        let mut visited: Table<usize, bool> = Table::with_capacity(256);
        let mut collapsed_hits = 0usize;

        // Frontier entries. `expanded` marks a node that has already been descended into: it
        // stays in the frontier at a penalised score so that a match living in the node's *own*
        // text (outside its children) can still come back as a hit, while its better-scoring
        // children are considered first.
        struct Entry {
            id: usize,
            score: f64,
            expanded: bool,
        }
        let mut frontier: Vec<Entry> = Vec::new();
        for &id in &self.root().children.clone() {
            let score = self.score_node(id, &terms);
            visited.mark(id);
            // Same rule as below: prune only a genuine zero.
            if score > 0.0 {
                frontier.push(Entry {
                    id,
                    score,
                    expanded: false,
                });
            }
        }

        while hits.len() < params.max_hits && !frontier.is_empty() {
            frontier.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.id.cmp(&b.id))
            });
            frontier.truncate(beam);
            let entry = frontier.remove(0);
            let node = &self.nodes[entry.id];
            if entry.expanded || node.is_leaf() {
                hits.push(self.hit(entry.id, entry.score));
                continue;
            }
            let cost = self.walk_cost(entry.id, params.routing);
            let expand = should_expand(&cost, params.trigger_pages, params.routing)
                && !should_merge(&cost, params.routing);
            if !expand {
                hits.push(self.hit(entry.id, entry.score));
                collapsed_hits += 1;
                continue;
            }
            frontier.push(Entry {
                id: entry.id,
                score: entry.score * PARENT_SELF_PENALTY,
                expanded: true,
            });
            for &child in &node.children.clone() {
                let child_score = self.score_node(child, &terms);
                visited.mark(child);
                // Only a ZERO-scoring child is pruned, and only because a subtree that
                // contains no query term at all cannot answer the question. A child that
                // scores above zero is always walked: its index carries its descendants'
                // titles and summaries, so "the term is somewhere under here" reaches it
                // however deep.
                if child_score > 0.0 {
                    frontier.push(Entry {
                        id: child,
                        score: child_score,
                        expanded: false,
                    });
                }
            }
        }
        WalkResult {
            hits,
            nodes_visited: visited.len(),
            nodes_total: self.nodes.len(),
            collapsed_hits,
        }
    }

    /// The pages `id` holds itself — those from its own start up to (not including) its first
    /// child's start page. A leaf holds its whole page range.
    #[must_use]
    pub fn own_residual_pages(&self, id: usize) -> u64 {
        let Some(node) = self.nodes.get(id) else {
            return 0;
        };
        match node.children.first() {
            None => node.page_range.len() as u64,
            Some(&first) => self.nodes[first]
                .page_range
                .start
                .saturating_sub(node.page_range.start) as u64,
        }
    }

    /// The `tree_optimize::Cost` argument for `id`, built from the precomputed subtree page
    /// spans: `span` is the whole subtree's pages, `residual` the pages the node itself holds
    /// before its first child, and `max_child_cost` the largest child's collapsed span.
    #[must_use]
    pub fn walk_cost(&self, id: usize, routing: u64) -> Cost {
        let Some(node) = self.nodes.get(id) else {
            return Cost {
                span: 0,
                routing,
                residual: 0,
                max_child_cost: None,
            };
        };
        let residual = self.own_residual_pages(id);
        let max_child_cost = node
            .children
            .iter()
            .map(|&c| self.nodes[c].subtree_pages)
            .max();
        Cost {
            span: node.subtree_pages,
            routing,
            residual,
            max_child_cost,
        }
    }

    fn hit(&self, id: usize, score: f64) -> Hit {
        let node = &self.nodes[id];
        Hit {
            node_id: id,
            score,
            title: node.title.clone(),
            heading_path: self.heading_path(id),
            page_range: node.page_range,
            byte_range: node.byte_range,
snippet: snippet(&self.section_text(id), 240),
        }
    }

    /// The PageIndex OSS JSON for this tree, via `wirefold::codec::syntax` (never
    /// `serde_json`). The result is a one-element array holding the root node, matching the
    /// shape PageIndex writes (`tree.json` is a list of top-level nodes).
    ///
    /// Node fields: `title`, `node_id` (4-digit, zero-padded), `start_index`, `end_index`
    /// (page numbers), `summary`, `structure` (the heading path), and `nodes` (children).
    #[must_use]
    pub fn to_pageindex_json(&self) -> SyntaxTerm {
        SyntaxTerm::Fourth(vec![self.pageindex_node(0)])
    }

    /// The same tree rendered as JSON text.
    #[must_use]
    pub fn to_pageindex_json_string(&self) -> String {
        render_surface(&self.to_pageindex_json(), Surface::Json)
    }

    fn pageindex_node(&self, id: usize) -> SyntaxTerm {
        let node = &self.nodes[id];
        let mut fields: Vec<(String, SyntaxTerm)> = Vec::with_capacity(7);
        fields.push(("title".into(), str_term(&node.title)));
        fields.push(("node_id".into(), str_term(&format!("{:04}", id))));
        fields.push((
            "structure".into(),
            str_term(&self.heading_path(id).join(" > ")),
        ));
        fields.push(("start_index".into(), num_term(node.page_range.start)));
        fields.push(("end_index".into(), num_term(node.page_range.end)));
        fields.push((
            "summary".into(),
            str_term(if node.summary.is_empty() {
                &node.title
            } else {
                &node.summary
            }),
        ));
        fields.push((
            "nodes".into(),
            SyntaxTerm::Fourth(
                node.children
                    .iter()
                    .map(|&c| self.pageindex_node(c))
                    .collect(),
            ),
        ));
        SyntaxTerm::Bu(fields)
    }
}

/// One retrieval result: a leaf (or a collapsed internal node) with its provenance.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// Node id of the hit.
    pub node_id: usize,
    /// BM25 score of the hit against the query.
    pub score: f64,
    /// Node title.
    pub title: String,
    /// Ancestor titles, outermost first, excluding the document root.
    pub heading_path: Vec<String>,
    /// Inclusive page span.
    pub page_range: PageRange,
    /// Byte span into the source document.
    pub byte_range: (usize, usize),
    /// Short text excerpt (whitespace-collapsed, truncated).
    pub snippet: String,
}

/// Walk parameters.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WalkParams {
    /// Frontier width per round. 1 = pure greedy descent.
    pub beam: usize,
    /// Stop once this many hits are collected.
    pub max_hits: usize,
    /// Routing cost passed to `tree_optimize` (`R(v)`).
    pub routing: u64,
    /// Expand trigger threshold passed to `tree_optimize` (`k`, in pages).
    pub trigger_pages: u64,
}

impl Default for WalkParams {
    fn default() -> Self {
        Self {
            beam: 4,
            max_hits: 5,
            routing: DEFAULT_ROUTING_COST,
            trigger_pages: DEFAULT_TRIGGER_PAGES,
        }
    }
}

/// A walk's hits plus what it cost.
#[derive(Clone, Debug, PartialEq)]
pub struct WalkResult {
    /// Hits, best first.
    pub hits: Vec<TreeHit>,
    /// Nodes whose score was computed during the walk (the sublinearity evidence).
    pub nodes_visited: usize,
    /// Total nodes in the tree.
    pub nodes_total: usize,
    /// Hits returned whole because `should_merge`/`should_expand` said not to descend.
    pub collapsed_hits: usize,
}

/// Public alias kept for symmetry with [`DocTree`]'s method signatures.
pub type TreeHit = Hit;

impl DocIndex {
    /// BM25 over the node's weighted term table.
    #[must_use]
    pub fn score(&self, id: usize, terms: &[String]) -> f64 {
        let Some(tf) = self.terms.get(id) else {
            return 0.0;
        };
        if terms.is_empty() {
            return 0.0;
        }
        // Length normalisation over the body field only: `len` is the section's own term
        // count, independent of the title/summary weights added to `tf`.
        let len = *self.lengths.get(id).unwrap_or(&1.0);
        let mut score = 0.0;
        for term in terms {
            let tf_v = tf.count(term) as f64;
            if tf_v <= 0.0 {
                continue;
            }
            let df_v = self.df.count(term) as f64;
            let n = self.n_docs as f64;
            let avg = if self.avg_len > 0.0 {
                self.avg_len
            } else {
                1.0
            };
            // The one BM25 formula (iotadb-bm25); this method only gathers tf, df and lengths.
            score += bm25::term(tf_v, df_v, n, len, avg, bm25::Params::default());
        }
        score
    }
}

fn snippet(text: &str, max_chars: usize) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let truncated: String = collapsed.chars().take(max_chars).collect();
    let cut = truncated.rfind(' ').unwrap_or(truncated.len());
    let mut out = truncated[..cut].to_string();
    out.push('…');
    out
}

fn str_term(s: &str) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Str(s.to_string()))
}

fn num_term(n: impl std::fmt::Display) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Num(n.to_string()))
}

/// Render a tree for a human: one line per node with depth, title, and page span.
#[must_use]
pub fn render_tree(tree: &DocTree) -> String {
    let mut out = String::new();
    let mut stack: Vec<usize> = tree.root().children.iter().rev().copied().collect();
    while let Some(id) = stack.pop() {
        let node = tree.node(id).expect("node id from the tree");
        let _ = writeln!(
            out,
            "{}{} [{}] p{}-{} b{}-{}",
            "  ".repeat(node.depth),
            node.title,
            node.subtree_pages,
            node.page_range.start,
            node.page_range.end,
            node.byte_range.0,
            node.byte_range.1
        );
        for &child in node.children.iter().rev() {
            stack.push(child);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::json_compat::{parse_json, TermExt};

    /// Fixture shaped so the walk *has* to descend: `Getting Started` holds its own text for
    /// two pages before its first child, and `Bluetooth Pairing` has two leaf children — the
    /// only shapes for which `tree_optimize::should_expand` says descending pays.
    const DOC: &str = "\
<!-- page 1 -->
# Getting Started

Install the headset and update the firmware.
<!-- page 2 -->
The firmware update takes about ten minutes over USB.
<!-- page 3 -->
## Bluetooth Pairing

Pair the left cup with your phone using the Bluetooth button.
<!-- page 4 -->
### Multipoint

Connect two devices at once with the custom button.
### Bluetooth Buttons

The left cup carries two physical buttons.
<!-- page 5 -->
## Charging

The USB-C port charges the battery in two hours.
<!-- page 6 -->
# Troubleshooting

Reset the headset by holding the power button.
";

    fn find<'a>(tree: &'a DocTree, title: &str) -> &'a DocNode {
        tree.nodes()
            .iter()
            .find(|n| n.title == title)
            .unwrap_or_else(|| panic!("no node titled {title}"))
    }

    // ── structure ────────────────────────────────────────────────────────────────────────────

    #[test]
    fn markdown_tree_has_parent_child_structure() {
        let tree = DocTree::from_markdown(DOC);
        let root = tree.root();
        assert_eq!(root.id, 0);
        assert_eq!(root.parent, None);
        assert_eq!(root.depth, 0);
        assert_eq!(root.children.len(), 2, "two top-level sections");

        let getting_started = find(&tree, "Getting Started");
        assert_eq!(getting_started.parent, Some(0));
        assert_eq!(getting_started.depth, 1);
        assert_eq!(getting_started.children.len(), 2);

        let pairing = find(&tree, "Bluetooth Pairing");
        assert_eq!(pairing.children.len(), 2, "two leaf subsections");
        let multipoint = find(&tree, "Multipoint");
        assert_eq!(multipoint.depth, 3);
        assert_eq!(multipoint.parent, Some(pairing.id));
        assert!(multipoint.is_leaf());
        assert_eq!(
            find(&tree, "Bluetooth Pairing").parent,
            Some(getting_started.id)
        );
        assert_eq!(find(&tree, "Charging").parent, Some(getting_started.id));
        assert_eq!(find(&tree, "Bluetooth Buttons").depth, 3);
    }

    #[test]
    fn byte_range_slice_is_exactly_the_section_text() {
        let tree = DocTree::from_markdown(DOC);
        for node in tree.nodes() {
            let slice = tree.section_text(node.id);
            assert_eq!(
                slice,
                &tree.source()[node.byte_range.0..node.byte_range.1],
                "node {} byte_range must round-trip",
                node.id
            );
        }
        let multipoint = find(&tree, "Multipoint");
        assert_eq!(
            tree.section_text(multipoint.id).trim(),
            "### Multipoint\n\nConnect two devices at once with the custom button."
        );
        let getting_started = find(&tree, "Getting Started");
        let body = tree.section_text(getting_started.id);
        assert!(body.contains("Install the headset"));
        assert!(body.contains("Multipoint"), "parent spans its subtree");
        assert!(!body.contains("Reset the headset"));
    }

    #[test]
    fn page_ranges_come_from_markers() {
        let tree = DocTree::from_markdown(DOC);
        let multipoint = find(&tree, "Multipoint");
        assert_eq!(multipoint.page_range, PageRange { start: 4, end: 4 });
        // A parent's page span covers its whole subtree: `Bluetooth Pairing` owns the text on
        // page 3 and both its children on page 4.
        let pairing = find(&tree, "Bluetooth Pairing");
        assert_eq!(pairing.page_range, PageRange { start: 3, end: 4 });
        let started = find(&tree, "Getting Started");
        assert_eq!(started.page_range, PageRange { start: 1, end: 5 });
        let charging = find(&tree, "Charging");
        assert_eq!(charging.page_range, PageRange { start: 5, end: 5 });
        let root = tree.root();
        assert_eq!(root.page_range, PageRange { start: 1, end: 6 });
    }

    #[test]
    fn text_range_tracks_lines() {
        let tree = DocTree::from_markdown(DOC);
        let node = find(&tree, "Multipoint");
        let (s, e) = node.text_range;
        assert!(e > s);
        let lines: Vec<&str> = tree.source().lines().collect();
        let body: String = lines[s..e].iter().copied().collect::<Vec<_>>().join("\n");
        assert!(body.starts_with("### Multipoint"));
        assert!(body.contains("custom button"));
    }

    // ── retrieval ────────────────────────────────────────────────────────────────────────────

    #[test]
    fn deep_leaf_is_rank_one_for_its_own_terms() {
        let tree = DocTree::from_markdown(DOC);
        // trigger_pages: 1 so the walk descends into the short `Bluetooth Pairing` subtree
        // instead of returning it whole (the default trigger is PageIndex's 5 pages).
        let params = WalkParams {
            trigger_pages: 1,
            ..WalkParams::default()
        };
        let hits = tree.search("multipoint custom button two devices", params);
        assert!(!hits.is_empty());
        assert_eq!(hits[0].title, "Multipoint");
        assert_eq!(
            hits[0].heading_path,
            vec!["Getting Started", "Bluetooth Pairing"]
        );
        assert_eq!(hits[0].page_range, PageRange { start: 4, end: 4 });
        assert!(hits[0].snippet.contains("custom button"));
        // With the DEFAULT 5-page trigger the same query returns the collapsed parent whole —
        // that is `should_expand` declining to descend, and it is the pruning behaviour.
        let collapsed = tree.search("firmware update", WalkParams::default());
        assert!(
            collapsed
                .iter()
                .any(|h| h.title == "Getting Started" || h.title == "Firmware Update"),
            "a query with no deeper hit comes back at the collapsed ancestor: {collapsed:?}"
        );
    }

    #[test]
    fn walk_reports_visited_nodes() {
        let tree = DocTree::from_markdown(DOC);
        let trace = tree.search_trace("charging battery", WalkParams::default());
        assert_eq!(trace.nodes_total, tree.len());
        assert!(trace.nodes_visited > 0);
        assert!(
            trace.nodes_visited < tree.len(),
            "walk should not score every node"
        );
    }

    // SYNTHETIC test — the 200-section document is generated, not held-out data. The only
    // claim here is structural (the walk visits fewer nodes than the tree has), not a quality
    // or accuracy claim.
    #[test]
    fn synthetic_200_section_walk_is_sublinear() {
        let mut doc = String::new();
        for chapter in 0..8 {
            let _ = writeln!(doc, "<!-- page {} -->", chapter + 1);
            let _ = writeln!(doc, "# Chapter {}", chapter);
            for section in 0..25 {
                let _ = writeln!(doc, "## Topic {} of chapter {}", section, chapter);
                let _ = writeln!(
                    doc,
                    "Body text for topic {} in chapter {} discussing subject {}.",
                    section,
                    chapter,
                    section * 7 + chapter
                );
            }
        }
        let tree = DocTree::from_markdown(&doc);
        assert_eq!(tree.len(), 1 + 8 + 200, "root + 8 chapters + 200 sections");
        // "63" occurs in exactly two section bodies — every other line's "subject" is shared,
        // so the discriminative term is the number, not the noun.
        let target = "63";
        let trace = tree.search_trace(target, WalkParams::default());
        assert!(!trace.hits.is_empty());
        assert!(
            trace.nodes_visited < trace.nodes_total,
            "SYNTHETIC: visited {} of {} nodes",
            trace.nodes_visited,
            trace.nodes_total
        );
        assert!(
            trace.nodes_visited * 2 <= trace.nodes_total,
            "SYNTHETIC: visited {} of {} nodes — expected at most half",
            trace.nodes_visited,
            trace.nodes_total
        );
        assert!(
            !trace.hits.is_empty(),
            "SYNTHETIC: the walk must still find the section naming {target}"
        );
        assert!(
            tree.section_text(trace.hits[0].node_id)
                .contains("subject 63"),
            "SYNTHETIC: top hit must be the section naming the query subject"
        );
    }

    // ── the other detector ───────────────────────────────────────────────────────────────────

    #[test]
    fn numbered_outline_on_plain_pdf_text() {
        let text = "\
Some running header text on the page.

1. Introduction
This chapter introduces the work.

1.1 Background
Earlier systems were slow.

1.1.1 Prior art
The prior art is documented here.

1.2 Contributions
We contribute a tree.

CHAPTER 2 METHOD
We describe the method.

Section 3.1 Results
The results are good.

SECTION 4 DISCUSSION
Discussion follows.

ARTICLE 5 CONCLUSION
We conclude.
";
        let tree = DocTree::build(text, NumberedOutline);
        let names: Vec<&str> = tree.nodes().iter().map(|n| n.title.as_str()).collect();
        assert!(names.contains(&"Introduction"), "got {names:?}");
        assert!(names.contains(&"Background"));
        assert!(names.contains(&"Prior art"));
        assert_eq!(find(&tree, "Background").depth, 2);
        assert_eq!(find(&tree, "Prior art").depth, 3);
        assert_eq!(find(&tree, "Contributions").depth, 2);
        assert_eq!(find(&tree, "METHOD").depth, 1);
        assert_eq!(find(&tree, "Results").depth, 1);
        assert_eq!(find(&tree, "DISCUSSION").depth, 1);
        assert_eq!(find(&tree, "CONCLUSION").depth, 1);
        assert_eq!(
            find(&tree, "Prior art").parent,
            Some(find(&tree, "Background").id)
        );
        assert_eq!(find(&tree, "Results").parent, Some(0));
        // A heading line is not duplicated into its own body twice; slicing is exact.
        let prior = find(&tree, "Prior art");
        assert_eq!(
            tree.section_text(prior.id).trim(),
            "1.1.1 Prior art\nThe prior art is documented here."
        );
    }

    #[test]
    fn numbered_outline_caps_headings() {
        let long = format!("1. {}\nbody", "word ".repeat(60));
        let headings = NumberedOutline.detect(&long);
        assert!(
            headings.is_empty(),
            "an over-long line is body text, not a heading"
        );
        let caps = "THIS IS A VERY LONG ALL CAPS SENTENCE THAT RUNS ON AND ON AND ON FOR FAR TOO LONG TO BE A SECTION TITLE AT ALL\nbody";
        assert!(NumberedOutline.detect(caps).is_empty());
        // A bare number with no title is not a heading.
        assert!(NumberedOutline.detect("1.\nbody").is_empty());
        // A markdown hash-tag is not a numbered heading.
        assert!(NumberedOutline.detect("#tag\nbody").is_empty());
    }

    #[test]
    fn title_case_outline_finds_unmarked_pdf_headings() {
        let text = "Help Guide\nWireless Noise Canceling Stereo Headset\n\nAbout the voice guidance\nThe headset plays a tone.\n\nLocation and function of parts\nTwenty components are listed.\n";
        let tree = DocTree::build(text, TitleCaseOutline);
        let names: Vec<&str> = tree.nodes().iter().map(|n| n.title.as_str()).collect();
        assert!(names.contains(&"About the voice guidance"), "got {names:?}");
        assert!(names.contains(&"Location and function of parts"));
        assert!(
            !names.contains(&"The headset plays a tone."),
            "body is not a heading"
        );
    }

    // ── edge cases ───────────────────────────────────────────────────────────────────────────

    #[test]
    fn empty_input_is_safe() {
        let tree = DocTree::from_markdown("");
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.root().children.len(), 0);
        assert_eq!(tree.root().page_range, PageRange { start: 1, end: 1 });
        assert!(tree.section_text(0).is_empty());
        assert!(tree.search("anything", WalkParams::default()).is_empty());
        let json = tree.to_pageindex_json_string();
        assert!(
            json.contains("\"title\""),
            "empty tree still exports: {json}"
        );
    }

    #[test]
    fn input_without_headings_becomes_one_node() {
        let text = "Just a paragraph.\nAnd another one.\nNo headings anywhere.\n";
        let tree = DocTree::from_markdown(text);
        assert_eq!(tree.len(), 1);
        assert_eq!(tree.root().title, "Document");
        assert_eq!(tree.section_text(0), text);
        // Every line is a preamble.
        assert_eq!(tree.search("paragraph", WalkParams::default()).len(), 0);
    }

    #[test]
    fn text_before_the_first_heading_is_a_preamble_node() {
        let text = "Disclaimer: nothing here is advice.\n\n# Real Section\nBody.\n";
        let tree = DocTree::from_markdown(text);
        assert_eq!(tree.root().children.len(), 2);
        let preamble = find(&tree, "Preamble");
        assert_eq!(preamble.parent, Some(0));
        assert_eq!(preamble.depth, 1);
        assert_eq!(
            tree.section_text(preamble.id).trim(),
            "Disclaimer: nothing here is advice."
        );
        let real = find(&tree, "Real Section");
        assert!(tree.section_text(real.id).starts_with("# Real Section"));
    }

    #[test]
    fn markers_out_of_order_are_preserved_verbatim() {
        let text = "<!-- page 7 -->\n# First\n\ntext\n<!-- page 2 -->\n# Second\n\ntext\n<!-- page 7 -->\n# Third\n\ntext\n";
        let markers = page_markers(text);
        assert_eq!(
            markers.iter().map(|m| m.page).collect::<Vec<_>>(),
            vec![7, 2, 7],
            "markers must not be sorted or de-duplicated"
        );
        let tree = DocTree::from_markdown(text);
        assert_eq!(find(&tree, "First").page_range.start, 7);
        assert_eq!(find(&tree, "Second").page_range.start, 2);
        assert_eq!(find(&tree, "Third").page_range.start, 7);
    }

    #[test]
    fn duplicate_titles_get_distinct_ids_and_ranges() {
        let text = "<!-- page 1 -->\n# Setup\n\nfirst body\n<!-- page 2 -->\n## Setup\n\nsecond body\n<!-- page 3 -->\n# Setup\n\nthird body\n";
        let tree = DocTree::from_markdown(text);
        let setups: Vec<&DocNode> = tree.nodes().iter().filter(|n| n.title == "Setup").collect();
        assert_eq!(setups.len(), 3);
        let ids: Vec<usize> = setups.iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(setups[0].depth, 1);
        assert_eq!(setups[1].depth, 2);
        assert_eq!(setups[2].depth, 1);
        assert!(setups[1].byte_range.0 < setups[1].byte_range.1);
        assert!(tree.section_text(1).contains("first body"));
        assert!(tree.section_text(2).contains("second body"));
        assert!(tree.section_text(3).contains("third body"));
    }

    #[test]
    fn deep_nesting_does_not_blow_the_stack_or_loop() {
        let mut doc = String::new();
        for level in 1..=6 {
            let _ = writeln!(doc, "{} Level {}", "#".repeat(level), level);
        }
        let _ = writeln!(doc, "## Level 1.1");
        let _ = writeln!(doc, "### Level 1.1.1");
        let _ = writeln!(doc, "leaf body");
        let tree = DocTree::from_markdown(&doc);
        let deepest = tree.nodes().iter().map(|n| n.depth).max().unwrap();
        assert_eq!(deepest, 6);
        assert_eq!(tree.root().children.len(), 1, "one level-1 heading");
    }

    // ── export ───────────────────────────────────────────────────────────────────────────────

    #[test]
    fn pageindex_export_matches_the_reference_shape() {
        let tree = DocTree::from_markdown(DOC);
        let json = tree.to_pageindex_json_string();
        let parsed: SyntaxTerm = parse_json(&json).expect("valid JSON");
        let arr = parsed.as_array().expect("PageIndex writes a list");
        assert_eq!(arr.len(), 1, "one top-level node (the root)");
        let root = &arr[0];
        assert_eq!(
            root.get("title").and_then(SyntaxTerm::as_str),
            Some("Document")
        );
        assert_eq!(
            root.get("node_id").and_then(SyntaxTerm::as_str),
            Some("0000")
        );
        assert_eq!(
            root.get("start_index").and_then(SyntaxTerm::as_u64),
            Some(1)
        );
        assert_eq!(root.get("end_index").and_then(SyntaxTerm::as_u64), Some(6));
        assert!(root.get("summary").is_some());
        assert!(root.get("structure").is_some());
        let kids = root
            .get("nodes")
            .and_then(SyntaxTerm::as_array)
            .expect("nodes[]");
        assert_eq!(kids.len(), 2);
        let started = kids[0]
            .get("nodes")
            .and_then(SyntaxTerm::as_array)
            .expect("nested");
        assert_eq!(started.len(), 2);
        // Leaf ids are zero-padded 4-digit strings, as in the reference tree.json.
        let json_str = json.to_string();
        assert!(
            json_str.contains("\"node_id\":\"0001\""),
            "ids must be 4-digit strings"
        );
    }

    #[test]
    fn pageindex_export_round_trips_through_the_crate_json_layer() {
        let tree = DocTree::from_markdown(DOC);
        let json = tree.to_pageindex_json_string();
        let back = parse_json::<SyntaxTerm>(&json).expect("parse");
        assert!(back.is_array());
        assert!(json.contains("\"start_index\""));
        assert!(json.contains("\"end_index\""));
        assert!(json.contains("\"summary\""));
    }

    // ── export shape lock ───────────────────────────────────────────────────────────────────

    /// Hash-only lock on the export: the exact rendered string for a two-section, two-page
    /// tree. Any change to a field name, field order, or id formatting breaks this, which is
    /// the point — the PageIndex consumer reads these bytes.
    #[test]
    fn pageindex_export_string_is_pinned() {
        let doc = "\
<!-- page 1 -->
# Alpha

The alpha body.
<!-- page 2 -->
## Beta

The beta body.
";
        let tree = DocTree::from_markdown(doc);
        let json = tree.to_pageindex_json_string();
        // The summaries come from the pyramid view, which is deterministic for fixed input.
        assert_eq!(json, TINY_TREE_JSON);
    }

    /// The pinned export for [`pageindex_export_string_is_pinned`]'s document.
    const TINY_TREE_JSON: &str = r#"[{"title":"Document","node_id":"0000","structure":"","start_index":1,"end_index":2,"summary":"Document","nodes":[{"title":"Alpha","node_id":"0001","structure":"","start_index":1,"end_index":2,"summary":"alpha the body page beta","nodes":[{"title":"Beta","node_id":"0002","structure":"Alpha","start_index":2,"end_index":2,"summary":"beta the body","nodes":[]}]}]}]"#;

    // ── tree_optimize wiring ────────────────────────────────────────────────────────────────

    #[test]
    fn walk_uses_tree_optimize_costs() {
        let tree = DocTree::from_markdown(DOC);
        let started = find(&tree, "Getting Started").id;
        let pairing = find(&tree, "Bluetooth Pairing").id;
        let cost = tree.walk_cost(started, 1);
        assert_eq!(cost.routing, 1);
        assert_eq!(cost.max_child_cost, Some(3), "pairing spans 3 pages");
        // `Getting Started` owns 2 pages before its first child, so expanding it (4) is
        // cheaper than collapsing it (6): the walk descends, which is what lets the deep
        // `Multipoint` leaf be reached at all.
        assert_eq!(tree.nodes()[started].subtree_pages, 6);
        assert!(matches!(
            crate::memory::tree_optimize::expand_decision(&cost, 1),
            crate::memory::tree_optimize::Decision::Expand
        ));
        assert!(
            tree.search("multipoint custom button", WalkParams::default())
                .len()
                > 1
        );

        // A one-page leaf is below the 5-page trigger: the walk must not try to expand it.
        let buttons = find(&tree, "Bluetooth Buttons").id;
        assert_eq!(tree.nodes()[buttons].subtree_pages, 1);
        assert_eq!(
            crate::memory::tree_optimize::expand_decision(&tree.walk_cost(buttons, 1), 1),
            crate::memory::tree_optimize::Decision::TriggerBelowThreshold
        );
// The merge law is the other half of the walk: a leaf costs exactly what it is
        // worth, so it merges; an internal node whose subtree costs more to walk than to
        // read does not. This asserted `== false || true`, which is a tautology — it was
        // a comment wearing a test's clothes, and it let clippy's logic-bug lint (rightly)
        // fail the crate. It now asserts both branches, so a regression in either shows up.
        assert!(
            crate::memory::tree_optimize::should_merge(&tree.walk_cost(buttons, 1), 1),
            "a one-page leaf is not worth a routing step"
        );
        assert!(
            !crate::memory::tree_optimize::should_merge(&tree.walk_cost(pairing, 1), 1),
            "a multi-page internal node is cheaper to descend into than to read whole"
        );

        // The walk reports collapsed hits separately from descended ones.
        let trace = tree.search_trace(
            "pairing the left cup with your phone",
            WalkParams::default(),
        );
        assert!(trace.collapsed_hits > 0, "short subtrees come back whole");
        assert!(trace.nodes_visited <= trace.nodes_total);
    }

    // ── real document ───────────────────────────────────────────────────────────────────────

    /// Builds a tree from the real 151-page Sony help-guide tree in
    /// `.pageindex/docs/pi-7c48ef6a16c8437eb121cee98cf5abbf/pages.json`,
    /// joining the per-page markdown with the `<!-- page N -->` markers the input contract
    /// expects.
    ///
    /// `#[ignore]`, like the crate's other real-data tests (`spanscore::tests::
    /// spanscore_real_data_*`). It used to `return` early with a printed note when the
    /// fixture was absent — which means the suite could report a green run in which this
    /// test verified nothing at all. An ignored test is visible as unrun; a silently
    /// skipping test is not. Run it with:
    /// `cargo test --lib real_pdf_text_tree_builds_and_retrieves -- --ignored`
    #[test]
    #[ignore = "needs the read-only PageIndex PDF fixture (151 pages) from the local .pageindex store"]
    fn real_pdf_text_tree_builds_and_retrieves() {
        let fixture = std::path::Path::new(
            ".pageindex/docs/pi-7c48ef6a16c8437eb121cee98cf5abbf/pages.json",
        );
        assert!(
            fixture.exists(),
            "fixture missing at {} — run with --ignored on a machine that has the PageIndex store",
            fixture.display()
        );
        let raw = std::fs::read_to_string(fixture).expect("read pages.json");
        let pages: SyntaxTerm = parse_json(&raw).expect("parse pages.json");
        let items = pages.as_array().expect("pages.json is a list");
        assert_eq!(items.len(), 151);
        let mut doc = String::new();
        for item in items {
            let page = item
                .get("page_index")
                .and_then(SyntaxTerm::as_u64)
                .unwrap_or(0);
            let markdown = item
                .get("markdown")
                .and_then(SyntaxTerm::as_str)
                .unwrap_or_default();
            let _ = writeln!(doc, "<!-- page {page} -->");
            let _ = writeln!(doc, "{markdown}");
        }
        let tree = DocTree::build(&doc, TitleCaseOutline);
        assert!(
            tree.len() > 20,
            "real document should yield a tree, got {}",
            tree.len()
        );
        assert!(tree.root().page_range.start >= 1);
        let hits = tree.search("noise canceling ambient sound modes", WalkParams::default());
        assert!(!hits.is_empty(), "real document must retrieve something");
        assert!(
            hits[0].page_range.start <= hits[0].page_range.end,
            "hit page range must be well formed"
        );
        let trace = tree.search_trace("battery charging power", WalkParams::default());
        assert!(trace.nodes_visited <= trace.nodes_total);
        // Cross-check the export against the reference tree that PageIndex wrote for it.
        let ref_path = std::path::Path::new(
            ".pageindex/docs/pi-7c48ef6a16c8437eb121cee98cf5abbf/tree.json",
        );
        if ref_path.exists() {
            let ref_json = std::fs::read_to_string(ref_path).expect("read tree.json");
            let reference = parse_json::<SyntaxTerm>(&ref_json).expect("parse reference tree");
            assert!(
                reference.as_array().is_some(),
                "reference is a list of nodes"
            );
            let ours: SyntaxTerm = parse_json(&tree.to_pageindex_json_string()).expect("ours");
            let ours_root = ours.as_array().unwrap()[0]
                .get("nodes")
                .and_then(SyntaxTerm::as_array)
                .expect("nodes[]")
                .len();
            let ref_top = reference.as_array().unwrap().len();
            assert!(ours_root > 0 && ref_top > 0);
        }
    }

    // ── PageIndex tree import ─────────────────────────────────────────────────────────────────

    /// Six SYNTHETIC pages; the tree below is hand-written in the PageIndex node shape.
    fn six_pages() -> Vec<String> {
        (1..=6)
            .map(|i| {
                format!(
                    "PAGE {i} filler about widgets and sprockets.\nSprocket tolerance is page {i} business.\n"
                )
            })
            .collect()
    }

    /// Three levels: Guide (1-6) > Assembly (2-4) > {Fasteners (3), Bearings (4)}; plus
    /// Guide > Testing (5-6).
    ///
    /// `Assembly` has TWO leaf children on purpose. `tree_optimize::should_expand` never
    /// expands a node with a single leaf child (expanding costs `routing + max(residual,
    /// child) = 2` against a span of `2`), so with one child the walk correctly returns the
    /// parent whole and never scores the leaf. That is the law working, not a bug — the
    /// fixture has to have a sibling for the leaf to be reachable.
    const HAND_TREE: &str = r#"[{
        "title": "Guide", "node_id": "0000", "start_index": 1, "end_index": 6,
        "summary": "A guide to widgets and sprockets.",
        "nodes": [
          {"title": "Assembly", "start_index": 2, "end_index": 4, "summary": "Assembling widgets.",
           "nodes": [
             {"title": "Fasteners", "start_index": 3, "end_index": 3, "summary": "Sprocket fasteners and torque."},
             {"title": "Bearings", "start_index": 4, "end_index": 4, "summary": "Bearing housings and fits."}
           ]},
          {"title": "Testing", "start_index": 5, "end_index": 6, "summary": "Testing widgets."}
        ]
    }]"#;

    #[test]
    fn from_pageindex_json_imports_structure_pages_and_retrieves() {
        let pages = six_pages();
        let tree = DocTree::from_pageindex_json(HAND_TREE, &pages).expect("hand tree imports");
        assert_eq!(tree.detector_name(), "pageindex-import");
        // root + Guide + Assembly + Fasteners + Bearings + Testing
        assert_eq!(tree.len(), 6);
        assert_eq!(tree.root().children.len(), 1);

        let guide = find(&tree, "Guide");
        assert_eq!(guide.page_range, PageRange { start: 1, end: 6 });
        assert_eq!(guide.depth, 1);
        let assembly = find(&tree, "Assembly");
        assert_eq!(assembly.page_range, PageRange { start: 2, end: 4 });
        assert_eq!(assembly.parent, Some(guide.id));
        assert_eq!(assembly.depth, 2);
        let fasteners = find(&tree, "Fasteners");
        assert_eq!(fasteners.page_range, PageRange { start: 3, end: 3 });
        assert_eq!(fasteners.depth, 3, "three levels deep");
        assert_eq!(fasteners.parent, Some(assembly.id));
        assert!(fasteners.is_leaf());
        assert_eq!(find(&tree, "Testing").parent, Some(guide.id));

        // The imported summary is kept verbatim, not replaced by the extractive one.
        assert_eq!(fasteners.summary, "Sprocket fasteners and torque.");

        // Byte ranges slice the joined document, which carries the page markers.
        for node in tree.nodes() {
            assert_eq!(
                tree.section_text(node.id),
                &tree.source()[node.byte_range.0..node.byte_range.1]
            );
        }
        let leaf_text = tree.section_text(fasteners.id);
        assert!(
            leaf_text.contains("PAGE 3"),
            "leaf text must be page 3: {leaf_text:?}"
        );
        assert!(!leaf_text.contains("PAGE 4"));

        // Ids are ours, assigned in document order — PageIndex's node_id is not carried.
        let ids: Vec<usize> = tree.nodes().iter().map(|n| n.id).collect();
        assert_eq!(ids, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(
            find(&tree, "Bearings").page_range,
            PageRange { start: 4, end: 4 }
        );

        // A query whose terms live on page 3 reaches the intended deep leaf at rank 1.
        let params = WalkParams {
            trigger_pages: 1,
            ..WalkParams::default()
        };
        let hits = tree.search("sprocket tolerance", params);
        assert!(!hits.is_empty(), "the walk must find something");
        assert_eq!(
            hits[0].title, "Fasteners",
            "the deep leaf must win, not its parent"
        );
        assert_eq!(hits[0].page_range, PageRange { start: 3, end: 3 });
        assert_eq!(hits[0].heading_path, vec!["Guide", "Assembly"]);
        assert_eq!(hits[0].node_id, fasteners.id);

        // REPLACES the test that pinned the old behaviour. It used to assert that a query
        // whose terms appear ONLY in a child's title and summary ("fasteners torque") found
        // NOTHING — recording the defect as if it were a design choice. It now asserts that
        // the same query REACHES that child: an internal node's index carries its whole
        // subtree's titles and summaries, so the ancestors score above zero, survive the
        // frontier, and the leaf is reachable however deep it sits.
        let by_summary = tree.search("fasteners torque", params);
        assert!(
            !by_summary.is_empty(),
            "a term living only in a child's title and summary must still reach it"
        );
        assert_eq!(
            by_summary[0].node_id, fasteners.id,
            "and it must be that child, not an ancestor collapsed over it"
        );
        assert!(hits[0].score <= by_summary[0].score);

        // An unrelated query still finds nothing: the fix did not make everything reachable.
        assert!(
            tree.search("helicopter rotor blade", params).is_empty(),
            "a query with no term anywhere in the document must return no hits"
        );
    }

    /// The defect and its fix, in the shape that triggered it: a term that exists ONLY in a
    /// deep leaf's summary, and separately ONLY in a mid-level child's title.
    ///
    /// Built from a PageIndex-shaped tree, because that is the only place a summary-only term
    /// can exist: in a detected tree the summary is a pyramid view OF THE SOURCE, so every
    /// summary term is by definition also body text and the test would prove nothing. An
    /// imported tree's summaries are external text, which is exactly the real case — a term
    /// living only in an LLM-written child summary while no page mentions it.
    ///
    /// The shape is chosen so `tree_optimize::should_expand` actually descends the path
    /// (each internal node owns at least one page before its first child, and `Navigation`
    /// has two leaf children). That is the cost law working, unchanged; a fixture the law
    /// collapses would test the law instead of the index.
    #[test]
    fn a_term_only_in_a_leaf_summary_and_a_child_title_reaches_the_leaf() {
        const SUMMARY_ONLY: &str = "torque";
        const TITLE_ONLY: &str = "gyroscope";
        // The page text mentions neither term, anywhere.
        let pages = vec![
            "This handbook covers maintenance for field equipment.\n".to_string(),
            "Compass work is done before every departure.\n".to_string(),
            "Align the housing using the four retaining screws.\n".to_string(),
            "Record the observed drift after a long flight.\n".to_string(),
            "Apply the specified setting to each fastener in order.\n".to_string(),
        ];
        let document = DocTree::document_from_pages(&pages);
        assert!(
            !document.contains(SUMMARY_ONLY),
            "the fixture must not leak the term"
        );
        assert!(
            !document.to_lowercase().contains(TITLE_ONLY),
            "the fixture must not leak the title term"
        );

        let tree = DocTree::from_pageindex_json(
            r#"[{"title":"Handbook","start_index":1,"end_index":5,"summary":"Field maintenance.",
                "nodes":[
                  {"title":"Navigation","start_index":2,"end_index":4,"summary":"Compass and housing work.",
                   "nodes":[
                     {"title":"Gyroscope Alignment","start_index":3,"end_index":3,"summary":"Housing alignment with retaining screws."},
                     {"title":"Compass Drift","start_index":4,"end_index":4,"summary":"Observed drift recording."}
                   ]},
                  {"title":"Fastener Spec","start_index":5,"end_index":5,"summary":"Fastener torque values in application order."}
                ]}]"#,
            &pages,
        )
        .expect("imports");

        let params = WalkParams {
            trigger_pages: 1,
            ..WalkParams::default()
        };
        let leaf = find(&tree, "Fastener Spec");
        let child = find(&tree, "Gyroscope Alignment");
        assert_eq!(leaf.depth, 2);
        assert_eq!(child.depth, 3, "the title-only term sits three levels down");
        assert!(
            leaf.summary.contains(SUMMARY_ONLY),
            "the fixture must put the term in the summary: {:?}",
            leaf.summary
        );

        // (a) The term exists ONLY in a deep leaf's summary: before the fix, no ancestor
        // scored above zero and this returned nothing at all.
        let hits = tree.search(SUMMARY_ONLY, params);
        assert!(
            !hits.is_empty(),
            "a term only a leaf's summary has must still reach that leaf"
        );
        assert_eq!(
            hits[0].node_id, leaf.id,
            "the leaf must be rank 1 for a term only it has"
        );

        // (b) The term exists ONLY in a mid-level child's TITLE.
        let hits = tree.search(TITLE_ONLY, params);
        assert!(!hits.is_empty(), "a title-only term must be reachable");
        assert_eq!(
            hits[0].node_id, child.id,
            "the titled child must be rank 1, not an ancestor over it"
        );

        // (c) Both terms at once: both leaves are reachable in the same walk, and neither
        // ancestor is returned in their place.
        let hits = tree.search("torque gyroscope", params);
        let reached: Vec<usize> = hits.iter().map(|h| h.node_id).collect();
        assert!(
            reached.contains(&leaf.id) && reached.contains(&child.id),
            "both leaves must be reachable together, got {reached:?}"
        );
        // Ancestors may still appear lower down the list: a node that was expanded is
        // re-queued at a penalised score and becomes a legitimate fallback hit. What must not
        // happen is an ancestor outranking the leaf for that leaf's OWN term — which is what
        // (a) and (b) assert above, at rank 1 each.

        // And a term the document genuinely does not contain still returns nothing: the fix
        // made subtrees that HOLD the term reachable, not every subtree reachable.
        assert!(
            tree.search("helicopter rotor blade", params).is_empty(),
            "a query with no term anywhere must return no hits"
        );
    }

    /// Determinism: the same query over the same tree returns the same hits, in the same
    /// order, with the same scores — run to run and in any order within one run. The index
    /// folds hashtrinity `Table`s, whose iteration order is not guaranteed, so this is worth
    /// pinning rather than assuming.
    #[test]
    fn the_walk_is_deterministic() {
        let pages = vec![
            "Overview of the widget assembly line.\n".to_string(),
            "Sprocket tolerance and fastener torque.\n".to_string(),
            "Bearing preload and gyroscope alignment.\n".to_string(),
        ];
        let tree = DocTree::from_pageindex_json(
            r#"[{"title":"Assembly","start_index":1,"end_index":2,"summary":"Widgets and sprockets.",
                "nodes":[{"title":"Fastener Torque","start_index":2,"end_index":2,"summary":"Sprocket fastener torque."}]},
                {"title":"Navigation","start_index":3,"end_index":3,"summary":"Bearing and gyroscope."}]"#,
            &pages,
        )
        .expect("imports");
        let params = WalkParams {
            trigger_pages: 1,
            ..WalkParams::default()
        };
        let queries = [
            "fastener torque",
            "gyroscope bearing",
            "sprocket",
            "widget assembly",
        ];
        for query in queries {
            let first = tree.search(query, params);
            for _ in 0..4 {
                let again = tree.search(query, params);
                let titles: Vec<&str> = first.iter().map(|h| h.title.as_str()).collect();
                let repeat: Vec<&str> = again.iter().map(|h| h.title.as_str()).collect();
                assert_eq!(repeat, titles, "hit order changed for {query:?}");
                for (a, b) in first.iter().zip(again.iter()) {
                    assert_eq!(a.node_id, b.node_id);
                    assert_eq!(a.score, b.score, "score changed for {query:?}");
                }
            }
            // Scores are also stable when queried in a different session order, because the
            // index is built once and the walk reads it.
            let mut other = vec![];
            for q in queries.iter().rev() {
                other.push((q.to_string(), tree.search(q, params)));
            }
            for (q, hits) in other {
                let reference = tree.search(&q, params);
                let a: Vec<(usize, f64)> = hits.iter().map(|h| (h.node_id, h.score)).collect();
                let b: Vec<(usize, f64)> = reference.iter().map(|h| (h.node_id, h.score)).collect();
                assert_eq!(a, b, "results for {q:?} depend on query order");
            }
        }
    }

    #[test]
    fn from_pageindex_json_clamps_bad_input_instead_of_panicking() {
        let pages = six_pages();
        // Missing node_id, inverted indices, out-of-range and zero indices, empty nodes,
        // a missing title, a missing summary, and a non-object entry mixed in.
        let messy = r#"[
            {"title": "Inverted", "start_index": 4, "end_index": 2},
            {"title": "", "start_index": 0, "end_index": 999, "nodes": []},
            {"start_index": 3, "summary": "no title here"},
            "not an object",
            {"title": "Fine", "start_index": 1, "end_index": 1, "nodes": [
                {"title": "Deep", "start_index": 2, "end_index": 2}
            ]}
        ]"#;
        let tree = DocTree::from_pageindex_json(messy, &pages).expect("messy tree still imports");
        // root + the four objects (the bare string is skipped)
        assert_eq!(tree.len(), 6);
        assert_eq!(
            find(&tree, "Inverted").page_range,
            PageRange { start: 2, end: 4 },
            "inverted indices are read as the same span, not a panic"
        );
        assert_eq!(
            find(&tree, "Untitled section").page_range,
            PageRange { start: 1, end: 6 },
            "0 and 999 are clamped into 1..=6"
        );
        // A missing title becomes a placeholder, and the node is still found by its summary.
        let untitled_with_summary = tree
            .nodes()
            .iter()
            .find(|n| n.summary == "no title here")
            .expect("the node is in the tree");
        assert_eq!(untitled_with_summary.title, "Untitled section");
        assert_eq!(
            untitled_with_summary.page_range,
            PageRange { start: 3, end: 3 }
        );
        // No summary in the tree means the extractive one is computed instead.
        let deep = find(&tree, "Deep");
        assert!(
            !deep.summary.is_empty(),
            "an imported node without a summary gets one"
        );
        assert_eq!(deep.page_range, PageRange { start: 2, end: 2 });
        // Every slice is still coherent after the clamping.
        for node in tree.nodes() {
            assert_eq!(
                tree.section_text(node.id),
                &tree.source()[node.byte_range.0..node.byte_range.1]
            );
            assert!(node.byte_range.0 <= node.byte_range.1);
        }
    }

    #[test]
    fn from_pageindex_json_rejects_junk_and_accepts_a_bare_object() {
        match DocTree::from_pageindex_json("not json at all", &six_pages()) {
            Err(PageIndexImportError::Json(msg)) => {
                assert!(
                    !msg.is_empty(),
                    "the parse message must survive for diagnosis"
                );
            }
            Err(other) => panic!("junk must be a Json error, got {other:?}"),
            Ok(_) => panic!("junk must not import"),
        }
        assert_eq!(
            DocTree::from_pageindex_json("[]", &six_pages()).err(),
            Some(PageIndexImportError::NoNodes)
        );
        assert_eq!(
            DocTree::from_pageindex_json("[1, 2, 3]", &six_pages()).err(),
            Some(PageIndexImportError::NoNodes),
            "an array of non-objects holds no nodes"
        );
        // A bare object is a one-node tree, not an error.
        let tree = DocTree::from_pageindex_json(
            r#"{"title":"Only","start_index":1,"end_index":2,"summary":"s"}"#,
            &six_pages(),
        )
        .expect("a bare object is a one-node tree");
        assert_eq!(tree.len(), 2);
        assert_eq!(
            find(&tree, "Only").page_range,
            PageRange { start: 1, end: 2 }
        );
    }

    #[test]
    fn pageindex_round_trip_preserves_node_count_titles_and_pages() {
        let tree = DocTree::from_markdown(DOC);
        let pages = vec![
            "Install the headset and update the firmware.\n".to_string(),
            "The firmware update takes about ten minutes over USB.\n".to_string(),
            "Pair the left cup with your phone using the Bluetooth button.\n".to_string(),
            "Connect two devices at once with the custom button.\nThe left cup carries two physical buttons.\n".to_string(),
            "The USB-C port charges the battery in two hours.\n".to_string(),
            "Reset the headset by holding the power button.\n".to_string(),
        ];
        let before: Vec<(String, PageRange)> = tree
            .nodes()
            .iter()
            .map(|n| (n.title.clone(), n.page_range))
            .collect();

        // markdown -> PageIndex JSON -> back
        let exported = tree.to_pageindex_json_string();
        let back =
            DocTree::from_pageindex_json(&exported, &pages).expect("our own export re-imports");

        assert_eq!(back.len(), tree.len(), "node count survives the round trip");
        let after: Vec<(String, PageRange)> = back
            .nodes()
            .iter()
            .map(|n| (n.title.clone(), n.page_range))
            .collect();
        assert_eq!(
            after, before,
            "titles and page ranges survive the round trip"
        );
        // Parent/child links and depth too.
        for node in tree.nodes() {
            let mirrored = back.node(node.id).expect("same ids");
            assert_eq!(mirrored.parent, node.parent, "node {} parent", node.id);
            assert_eq!(
                mirrored.children, node.children,
                "node {} children",
                node.id
            );
            assert_eq!(mirrored.depth, node.depth, "node {} depth", node.id);
        }
    }

    #[test]
    fn imported_parents_are_widened_to_cover_their_children() {
        // PageIndex trees are not strictly nested; a parent that excluded its child would
        // make `section_text` lie about what the section holds.
        let pages = six_pages();
        let tree = DocTree::from_pageindex_json(
            r#"[{"title":"Parent","start_index":2,"end_index":3,
                "nodes":[{"title":"Child","start_index":5,"end_index":5}]}]"#,
            &pages,
        )
        .expect("imports");
        let parent = find(&tree, "Parent");
        let child = find(&tree, "Child");
        assert_eq!(child.page_range, PageRange { start: 5, end: 5 });
        assert!(
            parent.page_range.start <= child.page_range.start
                && parent.page_range.end >= child.page_range.end,
            "parent {:?} must cover child {:?}",
            parent.page_range,
            child.page_range
        );
        assert!(tree.section_text(parent.id).contains("PAGE 5"));
    }

    /// A headingless document exports as an empty "Document" wrapper. Re-reading our own
    /// export must give back that root-only tree — not NoNodes — or a dump/replay ablation
    /// silently falls back to the detector path for the document and the run is mixed without
    /// anyone noticing. This is the bug the full-fixture arm run actually surfaced.
    #[test]
    fn an_empty_wrapper_reimports_as_a_root_only_tree() {
        let pages = vec![
            "A brochure page with only a picture caption.\n".to_string(),
            "Another caption, no headings anywhere.\n".to_string(),
        ];
        let detected = DocTree::build(&DocTree::document_from_pages(&pages), TitleCaseOutline);
        assert_eq!(
            detected.len(),
            1,
            "no headings were found, so the root is the whole document"
        );
        let exported = detected.to_pageindex_json_string();
        let back = DocTree::from_pageindex_json(&exported, &pages).expect("our export re-imports");
        assert_eq!(back.len(), 1);
        assert_eq!(back.root().title, "Document");
        // And a genuinely empty tree is still an error.
        assert_eq!(
            DocTree::from_pageindex_json("[]", &pages).err(),
            Some(PageIndexImportError::NoNodes)
        );
    }

    #[test]
    fn document_from_pages_marks_every_page_one_based() {
        let pages = vec!["first".to_string(), "second".to_string()];
        assert_eq!(
            DocTree::document_from_pages(&pages),
            "<!-- page 1 -->\nfirst\n<!-- page 2 -->\nsecond\n"
        );
        assert_eq!(
            page_markers(&DocTree::document_from_pages(&pages))
                .iter()
                .map(|m| m.page)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }
}

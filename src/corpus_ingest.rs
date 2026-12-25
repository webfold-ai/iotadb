//! # `corpus_ingest` — Zero-Raw-HTML Sharded `LXS3` + `Lorelake` + `s3_loop` Corpus Ingest & Serving.
//!
//! Provides deterministic sovereign & web-scale corpus ingestion (Tier 1 `.au` 1M–5M docs, Tier 2 33.4M CC)
//! directly into sharded immutable `LXS3` lexical segments in `Lorelake` without full-corpus BM25 rebuilds,
//! and persists **0 bytes of raw HTML**.
//!
//! ## Key Invariants
//! 1. **Zero Raw HTML Persistence:** Raw HTML responses from Common Crawl WARC or JSONL streams are
//!    stripped in-memory of scripts, styles, comments, and boilerplate tags. Only clean title, plain text /
//!    Markdown excerpts, and provenance `(canonical_url, content_sha256, warc_record_id, warc_date)` are
//!    persisted. No raw HTML tags or payloads exist in Lorelake chunks, manifests, or logs.
//! 2. **Deterministic Sharding:** Ingested documents are partitioned across `N` shards (`crawl_shard_{0..N-1}`)
//!    by the deterministic FNV-1a hash of `canonical_host`.
//! 3. **Deterministic `LXS3` Segments:** Each shard commits an immutable `LXS3` (`Bm25Index`) segment
//!    co-located with compact TSV metadata/excerpt chunks in `Lorelake` (`seal_to_dir`).
//! 4. **`s3_loop` Cloud Serving:** Sharded chunks and manifests can be published to S3 via `iotadb::s3_loop::publish`,
//!    and served with cold-start on demand via `iotadb::s3_loop::cold_start` and `query_serve`.

use std::collections::HashSet;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::time::Instant;

use sha2::{Digest, Sha256};

use crate::lex_bm25::{lex_bm25_tokenize, Bm25Index, LexBm25Segment};
#[cfg(test)]
use crate::lex_bm25::{Bm25Searcher, ScoringParity, SearchMode, TopK};
use crate::partition::PartitionStats;
use crate::{seal_to_dir, IndexInput, IndexKind, Lorelake, SealReport};

/// Truncate `s` to at most `max_bytes` bytes WITHOUT splitting a UTF-8 character.
///
/// `String::truncate` panics when the byte index is not a character boundary, and so
/// does a byte-index slice. The `.au` ingest hit exactly that on multibyte titles and
/// excerpts: a title whose 120th byte fell inside a multi-byte character panicked at
/// `title.truncate(120)` and killed the whole ingest run, which is why the Tier-1
/// service crash-looped instead of advancing through the WARC list.
fn truncate_at_char_boundary(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ─── URL Canonicalisation ────────────────────────────────────────────────────────

/// Canonicalize a web URL:
/// - Lowercase scheme (`http`, `https`) and host.
/// - Strip default ports (`:80` for http, `:443` for https).
/// - Strip fragment identifiers (`#...`).
/// - Strip tracking query parameters (`utm_*`, `ref`, `fbclid`, `gclid`, `mc_eid`).
/// - Sort remaining query parameters alphabetically by key.
/// - Normalize directory slashes (collapse consecutive `//+` in path).
///
/// Returns `Some((canonical_url, canonical_host))` or `None` if invalid.
pub fn canonicalize_url(raw: &str) -> Option<(String, String)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }

    // Strip fragment
    let without_frag = match s.split_once('#') {
        Some((head, _)) => head,
        None => s,
    };

    // Scheme
    let (scheme, rest) = if let Some((sch, rest)) = without_frag.split_once("://") {
        (sch.to_ascii_lowercase(), rest)
    } else {
        ("http".to_string(), without_frag)
    };

    if scheme != "http" && scheme != "https" {
        return None;
    }

    // Split authority from path + query
    let (authority, path_and_query) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };

    // Strip userinfo if present
    let host_and_port = match authority.rsplit_once('@') {
        Some((_, hp)) => hp,
        None => authority,
    };

    // Split host and port
    let (raw_host, port_opt) = match host_and_port.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) => {
            let port_num = p.parse::<u16>().ok()?;
            (h, Some(port_num))
        }
        _ => (host_and_port, None),
    };

    let canonical_host = raw_host.trim_end_matches('.').to_ascii_lowercase();
    if canonical_host.is_empty() {
        return None;
    }

    // Filter out default ports
    let effective_port = match port_opt {
        Some(80) if scheme == "http" => None,
        Some(443) if scheme == "https" => None,
        other => other,
    };

    // Split path and query
    let (raw_path, raw_query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };

    // Normalize path slashes: collapse `//+` to `/`
    let mut clean_path = String::with_capacity(raw_path.len() + 1);
    let mut prev_slash = false;
    for c in raw_path.chars() {
        if c == '/' {
            if !prev_slash {
                clean_path.push('/');
                prev_slash = true;
            }
        } else {
            clean_path.push(c);
            prev_slash = false;
        }
    }
    if clean_path.is_empty() {
        clean_path.push('/');
    }

    // Process query params
    let mut query_params: Vec<(String, String)> = Vec::new();
    if let Some(q) = raw_query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((key, val)) => (key, val),
                None => (pair, ""),
            };
            let lower_k = k.to_ascii_lowercase();
            // Tracking parameter suppression
            if lower_k.starts_with("utm_")
                || lower_k == "ref"
                || lower_k == "fbclid"
                || lower_k == "gclid"
                || lower_k == "mc_eid"
            {
                continue;
            }
            query_params.push((k.to_string(), v.to_string()));
        }
        // Sort deterministically
        query_params.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    }

    let mut canonical_url = String::with_capacity(raw.len() + 16);
    canonical_url.push_str(&scheme);
    canonical_url.push_str("://");
    canonical_url.push_str(&canonical_host);
    if let Some(port) = effective_port {
        canonical_url.push(':');
        canonical_url.push_str(&port.to_string());
    }
    canonical_url.push_str(&clean_path);

    if !query_params.is_empty() {
        canonical_url.push('?');
        for (i, (k, v)) in query_params.iter().enumerate() {
            if i > 0 {
                canonical_url.push('&');
            }
            canonical_url.push_str(k);
            if !v.is_empty() {
                canonical_url.push('=');
                canonical_url.push_str(v);
            }
        }
    }

    Some((canonical_url, canonical_host))
}

// ─── 64-bit SimHash Near-Duplicate Suppression ───────────────────────────────────

/// Compute 64-bit Sha256-derived hash of bytes for uniform bit distribution.
#[inline]
pub fn shingle_hash64(bytes: &[u8]) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[0..8].try_into().unwrap())
}

/// Compute 64-bit SimHash over 3-word shingles of extracted clean text.
pub fn compute_simhash(text: &str) -> u64 {
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_ascii_lowercase())
        .collect();

    if words.is_empty() {
        return 0;
    }

    let mut v = [0i32; 64];

    if words.len() < 3 {
        let single = words.join(" ");
        let h = shingle_hash64(single.as_bytes());
        for (b, slot) in v.iter_mut().enumerate() {
            if (h >> b) & 1 == 1 {
                *slot += 1;
            } else {
                *slot -= 1;
            }
        }
    } else {
        for window in words.windows(3) {
            let shingle = format!("{} {} {}", window[0], window[1], window[2]);
            let h = shingle_hash64(shingle.as_bytes());
            for (b, slot) in v.iter_mut().enumerate() {
                if (h >> b) & 1 == 1 {
                    *slot += 1;
                } else {
                    *slot -= 1;
                }
            }
        }
    }

    let mut fingerprint = 0u64;
    for (b, &score) in v.iter().enumerate() {
        if score > 0 {
            fingerprint |= 1u64 << b;
        }
    }
    fingerprint
}

/// Hamming distance between two 64-bit fingerprints.
#[inline]
pub fn simhash_hamming(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

/// Near-duplicate filter based on 64-bit SimHash with Hamming distance threshold <= 3.
/// Uses a 4 x 16-bit band LSH index for exact O(1) amortized deduplication.
#[derive(Default, Clone)]
pub struct SimHashFilter {
    entries: Vec<(u64, String)>,
    bands: [std::collections::HashMap<u16, Vec<u32>>; 4],
}

impl SimHashFilter {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            bands: [
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
                std::collections::HashMap::new(),
            ],
        }
    }

    /// Check if `hash` is within Hamming distance <= 3 of any previously seen hash.
    /// If duplicate, returns `Some(canonical_url)` of the first match.
    /// If unique, records `hash` and returns `None`.
    pub fn check_or_insert(&mut self, hash: u64, url: &str) -> Option<String> {
        // By the pigeonhole principle, any two 64-bit hashes with Hamming distance <= 3
        // must share at least one identical 16-bit band among the 4 bands (64 / 16 = 4).
        for band_idx in 0..4 {
            let band_val = ((hash >> (band_idx * 16)) & 0xFFFF) as u16;
            if let Some(candidates) = self.bands[band_idx].get(&band_val) {
                for &cand_idx in candidates {
                    let (seen_hash, ref seen_url) = self.entries[cand_idx as usize];
                    if simhash_hamming(hash, seen_hash) <= 3 {
                        return Some(seen_url.clone());
                    }
                }
            }
        }

        // Unique document: record in entries and index in all 4 bands
        let new_idx = self.entries.len() as u32;
        self.entries.push((hash, url.to_string()));
        for (band_idx, band) in self.bands.iter_mut().enumerate() {
            let band_val = ((hash >> (band_idx * 16)) & 0xFFFF) as u16;
            band.entry(band_val).or_default().push(new_idx);
        }
        None
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

// ─── Zero Raw HTML Persistence: HTML Cleaning & Extraction ─────────────────────

/// Document extracted from raw HTML in memory, dropping raw HTML completely.
#[derive(Clone, Debug)]
pub struct ExtractedDoc {
    pub canonical_url: String,
    pub canonical_host: String,
    pub title: String,
    pub clean_text: String,
    pub excerpt: String,
    pub content_sha256: String,
    pub warc_record_id: String,
    pub warc_date: String,
    pub simhash: u64,
}

/// Longest title the fallback (first text line) may produce, in bytes.
pub const MAX_FALLBACK_TITLE_BYTES: usize = 120;
/// Excerpt length, in chars.
pub const EXCERPT_CHARS: usize = 500;
/// Longest entity body (between `&` and `;`) that `decode_html_entities` will look at.
/// The longest real one we decode is `#x10FFFF` (8 bytes); the bound keeps a run of bare `&`
/// from turning the decoder quadratic.
const MAX_ENTITY_BYTES: usize = 16;

/// Truncate `s` to at most `max_bytes` bytes without splitting a UTF-8 scalar.
/// (`String::truncate` panics when the cut is not on a char boundary; this was the
/// `tier1-au-ingest` crash loop.)
pub fn truncate_to_char_boundary(s: &mut String, max_bytes: usize) {
    if s.len() <= max_bytes {
        return;
    }
    let mut cut = max_bytes;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
}

/// Excerpt of `text`: the whole text up to [`EXCERPT_CHARS`] chars, else the first
/// [`EXCERPT_CHARS`] chars (cut on a char boundary), right-trimmed, plus `...`.
pub fn make_excerpt(text: &str) -> String {
    if text.len() <= EXCERPT_CHARS {
        return text.to_string();
    }
    match text.char_indices().nth(EXCERPT_CHARS) {
        Some((idx, _)) => format!("{}...", text[..idx].trim_end()),
        None => text.to_string(),
    }
}

/// Decode basic HTML entities.
pub fn decode_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    let b = s.as_bytes();
    while i < b.len() {
        if b[i] == b'&' {
            let window_end = (i + 2 + MAX_ENTITY_BYTES).min(b.len());
            if let Some(semi) = b[i..window_end].iter().position(|&c| c == b';') {
                let entity = &s[i + 1..i + semi];
                match entity {
                    "nbsp" => {
                        out.push(' ');
                        i += semi + 1;
                        continue;
                    }
                    "amp" => {
                        out.push('&');
                        i += semi + 1;
                        continue;
                    }
                    "lt" => {
                        out.push('<');
                        i += semi + 1;
                        continue;
                    }
                    "gt" => {
                        out.push('>');
                        i += semi + 1;
                        continue;
                    }
                    "quot" => {
                        out.push('"');
                        i += semi + 1;
                        continue;
                    }
                    "apos" | "#39" => {
                        out.push('\'');
                        i += semi + 1;
                        continue;
                    }
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        if let Ok(code) = u32::from_str_radix(&entity[2..], 16) {
                            if let Some(c) = char::from_u32(code) {
                                out.push(c);
                                i += semi + 1;
                                continue;
                            }
                        }
                    }
                    _ if entity.starts_with('#') => {
                        if let Ok(code) = entity[1..].parse::<u32>() {
                            if let Some(c) = char::from_u32(code) {
                                out.push(c);
                                i += semi + 1;
                                continue;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        // Copy the literal run up to the next '&' as a str slice. (This used to push
        // `b[i] as char` per byte, which turned every UTF-8 continuation byte into a
        // Latin-1 char: mojibake in titles/excerpts/index text and ~2x the bytes.)
        // `i` is on a char boundary here (start of text, or just after an ASCII '&' or ';').
        let run_end = b[i + 1..]
            .iter()
            .position(|&c| c == b'&')
            .map_or(b.len(), |p| i + 1 + p);
        out.push_str(&s[i..run_end]);
        i = run_end;
    }
    out
}

/// Extract clean title and Markdown/plain text representation from raw HTML.
/// All `<script>`, `<style>`, `<!-- -->`, `<noscript>`, and HTML tags are completely removed.
/// Raw HTML is dropped immediately.
pub fn extract_html(
    raw_html: &str,
    canonical_url: &str,
    canonical_host: &str,
    warc_record_id: &str,
    warc_date: &str,
) -> ExtractedDoc {
    let mut text = String::with_capacity(raw_html.len() / 2);
    let mut title = String::new();

    // 1. Remove comments
    let mut clean_src = String::with_capacity(raw_html.len());
    let mut cursor = 0;
    while let Some(start) = raw_html[cursor..].find("<!--") {
        let abs_start = cursor + start;
        clean_src.push_str(&raw_html[cursor..abs_start]);
        if let Some(end) = raw_html[abs_start..].find("-->") {
            cursor = abs_start + end + 3;
        } else {
            cursor = raw_html.len();
            break;
        }
    }
    clean_src.push_str(&raw_html[cursor..]);

    // 2. Remove script / style / noscript tags and extract title
    let mut filtered_src = String::with_capacity(clean_src.len());
    let mut cursor = 0;
    let lower_src = clean_src.to_ascii_lowercase();

    // Extract title if present
    if let Some(t_start) = lower_src.find("<title") {
        if let Some(t_tag_end) = lower_src[t_start..].find('>') {
            let t_content_start = t_start + t_tag_end + 1;
            if let Some(t_end) = lower_src[t_content_start..].find("</title>") {
                let raw_title = &clean_src[t_content_start..t_content_start + t_end];
                title = decode_html_entities(raw_title).trim().to_string();
            }
        }
    }

    while cursor < clean_src.len() {
        if let Some(tag_start) = lower_src[cursor..].find('<') {
            let abs_tag_start = cursor + tag_start;
            filtered_src.push_str(&clean_src[cursor..abs_tag_start]);

            // Check if <script, <style, <noscript
            let tag_tail = &lower_src[abs_tag_start..];
            if tag_tail.starts_with("<script") {
                if let Some(end) = tag_tail.find("</script>") {
                    cursor = abs_tag_start + end + 9;
                    continue;
                }
            } else if tag_tail.starts_with("<style") {
                if let Some(end) = tag_tail.find("</style>") {
                    cursor = abs_tag_start + end + 8;
                    continue;
                }
            } else if tag_tail.starts_with("<noscript") {
                if let Some(end) = tag_tail.find("</noscript>") {
                    cursor = abs_tag_start + end + 11;
                    continue;
                }
            }

            if let Some(tag_end) = clean_src[abs_tag_start..].find('>') {
                let tag_content = &clean_src[abs_tag_start + 1..abs_tag_start + tag_end];
                let tag_lower = tag_content.trim().to_ascii_lowercase();
                let tag_name = tag_lower.split_whitespace().next().unwrap_or("");

                // Emit Markdown breaks for block tags
                match tag_name {
                    "h1" => filtered_src.push_str("\n# "),
                    "h2" => filtered_src.push_str("\n## "),
                    "h3" => filtered_src.push_str("\n### "),
                    "h4" => filtered_src.push_str("\n#### "),
                    "h5" => filtered_src.push_str("\n##### "),
                    "h6" => filtered_src.push_str("\n###### "),
                    "p" | "div" | "article" | "section" => filtered_src.push('\n'),
                    "br" | "hr" => filtered_src.push('\n'),
                    "li" => filtered_src.push_str("\n* "),
                    _ => {}
                }
                cursor = abs_tag_start + tag_end + 1;
            } else {
                cursor = clean_src.len();
            }
        } else {
            filtered_src.push_str(&clean_src[cursor..]);
            break;
        }
    }

    // 3. Decode entities and normalize whitespace
    let decoded = decode_html_entities(&filtered_src);
    for line in decoded.lines() {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(trimmed);
        }
    }

    // Fallback title to first line if title tag was absent
    if title.is_empty() {
        title = text
            .lines()
            .next()
            .unwrap_or("Untitled")
            .trim_start_matches('#')
            .trim()
            .to_string();
        truncate_to_char_boundary(&mut title, MAX_FALLBACK_TITLE_BYTES);
        // The cut may leave trailing whitespace; keep the title tidy.
        title.truncate(title.trim_end().len());
    }

    // Compute content sha256
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    let content_sha256 = format!("{:x}", hasher.finalize());

    // Generate clean excerpt (up to 500 chars)
    let excerpt = make_excerpt(&text);

    let simhash = compute_simhash(&text);

    ExtractedDoc {
        canonical_url: canonical_url.to_string(),
        canonical_host: canonical_host.to_string(),
        title,
        clean_text: text,
        excerpt,
        content_sha256,
        warc_record_id: warc_record_id.to_string(),
        warc_date: warc_date.to_string(),
        simhash,
    }
}

// ─── Compact TSV Metadata Chunk Serialization (Zero serde_json) ────────────────

/// Record stored in Lorelake data chunks representing document metadata and excerpt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocMetadataRecord {
    pub doc_id: u64,
    pub canonical_url: String,
    pub content_sha256: String,
    pub warc_record_id: String,
    pub warc_date: String,
    pub title: String,
    pub excerpt: String,
}

fn escape_tsv_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\\' => out.push_str("\\\\"),
            _ => out.push(c),
        }
    }
    out
}

fn unescape_tsv_field(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('t') => out.push('\t'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Encode records to compact TSV bytes:
/// `doc_id\tcanonical_url\tcontent_sha256\twarc_record_id\twarc_date\ttitle\texcerpt\n`
pub fn encode_metadata_tsv(records: &[DocMetadataRecord]) -> Vec<u8> {
    let mut out = Vec::new();
    for r in records {
        let line = format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            r.doc_id,
            escape_tsv_field(&r.canonical_url),
            escape_tsv_field(&r.content_sha256),
            escape_tsv_field(&r.warc_record_id),
            escape_tsv_field(&r.warc_date),
            escape_tsv_field(&r.title),
            escape_tsv_field(&r.excerpt)
        );
        out.extend_from_slice(line.as_bytes());
    }
    out
}

/// Decode records from compact TSV bytes.
pub fn decode_metadata_tsv(bytes: &[u8]) -> Vec<DocMetadataRecord> {
    let mut records = Vec::new();
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 7 {
            if let Ok(doc_id) = parts[0].parse::<u64>() {
                records.push(DocMetadataRecord {
                    doc_id,
                    canonical_url: unescape_tsv_field(parts[1]),
                    content_sha256: unescape_tsv_field(parts[2]),
                    warc_record_id: unescape_tsv_field(parts[3]),
                    warc_date: unescape_tsv_field(parts[4]),
                    title: unescape_tsv_field(parts[5]),
                    excerpt: unescape_tsv_field(parts[6]),
                });
            }
        }
    }
    records
}

/// Fast lookup of a specific document record from TSV bytes without parsing all records.
pub fn find_metadata_record_in_tsv(bytes: &[u8], target_doc_id: u64) -> Option<DocMetadataRecord> {
    let target_prefix = format!("{target_doc_id}\t");
    let text = String::from_utf8_lossy(bytes);
    for line in text.lines() {
        if line.starts_with(&target_prefix) {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 7 {
                return Some(DocMetadataRecord {
                    doc_id: target_doc_id,
                    canonical_url: unescape_tsv_field(parts[1]),
                    content_sha256: unescape_tsv_field(parts[2]),
                    warc_record_id: unescape_tsv_field(parts[3]),
                    warc_date: unescape_tsv_field(parts[4]),
                    title: unescape_tsv_field(parts[5]),
                    excerpt: unescape_tsv_field(parts[6]),
                });
            }
        }
    }
    None
}

// ─── Streaming WARC & JSONL Parsers ───────────────────────────────────────────────

/// Raw unindexed record from WARC or JSONL.
#[derive(Clone, Debug)]
pub struct RawRecord {
    pub url: String,
    pub warc_record_id: String,
    pub warc_date: String,
    pub html_or_text: String,
    pub is_html: bool,
    pub title: Option<String>,
}

/// Record types accepted by a WARC container reader.
#[derive(Clone, Copy, Debug, Default)]
pub enum WarcMode {
    #[default]
    Warc,
    Wet,
    Auto,
}

/// URL filters shared by the reader and writer (canonical hosts, exact allowlist matching).
#[derive(Clone, Debug, Default)]
pub struct WarcFilter {
    pub tld: Option<String>,
    pub host_allowlist: Option<std::sync::Arc<HashSet<String>>>,
}

impl WarcFilter {
    pub fn from_config(config: &IngestConfig) -> Self {
        Self {
            tld: config.tld.as_deref().map(normalize_tld),
            host_allowlist: config.host_allowlist.clone().map(std::sync::Arc::new),
        }
    }

    fn rejection(&self, url: &str) -> Option<bool> {
        if self.tld.is_none() && self.host_allowlist.is_none() {
            return None;
        }
        let (_, host) = canonicalize_url(url)?;
        if let Some(tld) = &self.tld {
            let tld = normalize_tld(tld);
            if !host.ends_with(&tld) && host != tld[1..] {
                return Some(true);
            }
        }
        if self
            .host_allowlist
            .as_ref()
            .is_some_and(|hosts| !hosts.contains(&host))
        {
            return Some(false);
        }
        None
    }
}

fn normalize_tld(tld: &str) -> String {
    let tld = tld.to_ascii_lowercase();
    if tld.starts_with('.') {
        tld
    } else {
        format!(".{tld}")
    }
}

/// Reads streaming Common Crawl WARC/WET (either member-aware gzip or uncompressed).
pub struct WarcStreamReader<R: Read> {
    reader: BufReader<Box<dyn Read + Send>>,
    line_buf: Vec<u8>,
    skipped_records: u64,
    mode: WarcMode,
    filter: WarcFilter,
    pub tld_filtered_early: u64,
    pub host_filtered_early: u64,
    pub records_seen_early: u64,
    /// Uncompressed body bytes discarded by URL filtering.
    pub bytes_filtered_early: u64,
    _marker: std::marker::PhantomData<R>,
}

/// Longest WARC/HTTP header line we will buffer; a longer one is cut (the rest is read as the next "line", i.e. junk).
const MAX_HEADER_LINE_BYTES: u64 = 64 * 1024;
/// Most header lines one WARC record may carry before we call it malformed.
const MAX_WARC_HEADER_LINES: usize = 512;
/// Largest `Content-Length` we will allocate for. Common Crawl truncates bodies at 1 MiB, so
/// anything bigger is hostile or corrupt: it is skipped (and counted), never allocated.
const MAX_WARC_RECORD_BYTES: usize = 64 * 1024 * 1024;
/// HTTP headers are searched for the blank line only in this prefix of the payload.
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

impl<R: Read + Send + 'static> WarcStreamReader<R> {
    pub fn new(stream: R) -> io::Result<Self> {
        Self::with_options(stream, WarcMode::Warc, WarcFilter::default())
    }

    pub fn with_options(mut stream: R, mode: WarcMode, filter: WarcFilter) -> io::Result<Self> {
        let mut magic = [0u8; 2];
        let mut n = 0;
        while n < magic.len() {
            let count = stream.read(&mut magic[n..])?;
            if count == 0 {
                break;
            }
            n += count;
        }
        let boxed: Box<dyn Read + Send> = if n == 2 && magic == [0x1f, 0x8b] {
            // Reconstruct stream with magic prefix
            let chained = io::Cursor::new(magic).chain(stream);
            Box::new(flate2::read::MultiGzDecoder::new(chained))
        } else if n > 0 {
            let chained = io::Cursor::new(magic[..n].to_vec()).chain(stream);
            Box::new(chained)
        } else {
            Box::new(io::empty())
        };
        Ok(Self {
            reader: BufReader::with_capacity(256 * 1024, boxed),
            line_buf: Vec::with_capacity(512),
            skipped_records: 0,
            mode,
            filter,
            tld_filtered_early: 0,
            host_filtered_early: 0,
            records_seen_early: 0,
            bytes_filtered_early: 0,
            _marker: std::marker::PhantomData,
        })
    }

    /// Records that were malformed or oversized and were skipped (not an error, not fatal).
    pub fn skipped_records(&self) -> u64 {
        self.skipped_records
    }

    /// Read one `\n`-terminated line of at most [`MAX_HEADER_LINE_BYTES`] bytes into `line`,
    /// replacing invalid UTF-8 (a binary junk line used to make `read_line` return `InvalidData`
    /// and abort the whole WARC). Returns the bytes consumed; 0 means EOF.
    fn read_line_lossy(&mut self, line: &mut String) -> io::Result<usize> {
        self.line_buf.clear();
        let n = (&mut self.reader)
            .take(MAX_HEADER_LINE_BYTES)
            .read_until(b'\n', &mut self.line_buf)?;
        line.clear();
        line.push_str(&String::from_utf8_lossy(&self.line_buf));
        Ok(n)
    }

    /// Discard `n` payload bytes without allocating them.
    fn skip_bytes(&mut self, n: usize) -> io::Result<()> {
        let mut remaining = n;
        while remaining > 0 {
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated WARC payload",
                ));
            }
            let count = remaining.min(available.len());
            self.reader.consume(count);
            remaining -= count;
        }
        Ok(())
    }

    /// Discard a rejected payload without allocating/decoding its body. For responses only,
    /// inspect a bounded stack prefix so non-200 and malformed HTTP retain legacy statistics.
    fn skip_filtered_payload(&mut self, n: usize, conversion: bool) -> io::Result<Option<usize>> {
        if conversion {
            self.skip_bytes(n)?;
            return Ok(Some(n));
        }
        let mut prefix = [0u8; MAX_HTTP_HEADER_BYTES];
        let count = n.min(prefix.len());
        self.reader.read_exact(&mut prefix[..count])?;
        self.skip_bytes(n - count)?;
        let Some(start) = http_body_start(&prefix[..count]) else {
            self.skipped_records += 1;
            return Ok(None);
        };
        let first_line = prefix[..start]
            .split(|b| *b == b'\n')
            .next()
            .unwrap_or_default();
        Ok(first_line
            .windows(3)
            .any(|w| w == b"200")
            .then_some(n - start))
    }

    /// Read the next accepted response (HTTP 200) or conversion record, according to mode.
    ///
    /// Hostile or corrupt input never panics and never aborts the stream by itself: junk between
    /// records, non-UTF-8 header bytes, absurd `Content-Length`, and HTTP payloads without a header
    /// terminator are skipped and counted in [`Self::skipped_records`]. Only a real I/O error
    /// (truncated payload, corrupt gzip member) is returned as `Err`.
    pub fn next_record(&mut self) -> io::Result<Option<RawRecord>> {
        let mut line = String::new();
        let mut warc_type = String::new();
        let mut warc_uri = String::new();
        let mut warc_date = String::new();
        let mut warc_record_id = String::new();
        loop {
            if self.read_line_lossy(&mut line)? == 0 {
                return Ok(None);
            }

            let trimmed = line.trim();
            if !(trimmed.starts_with("WARC/1.0") || trimmed.starts_with("WARC/1.1")) {
                continue;
            }

            // Parse WARC headers
            warc_type.clear();
            warc_uri.clear();
            warc_date.clear();
            warc_record_id.clear();
            let mut content_length: usize = 0;
            let mut header_lines = 0usize;
            let mut header_overflow = false;

            loop {
                if self.read_line_lossy(&mut line)? == 0 {
                    break;
                }
                let hline = line.trim();
                if hline.is_empty() {
                    break;
                }
                header_lines += 1;
                if header_lines > MAX_WARC_HEADER_LINES {
                    header_overflow = true;
                    break;
                }
                if let Some((k, v)) = hline.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    if key.eq_ignore_ascii_case("warc-type") {
                        warc_type.clear();
                        warc_type.push_str(val);
                    } else if key.eq_ignore_ascii_case("warc-target-uri") {
                        warc_uri.clear();
                        warc_uri.push_str(val);
                    } else if key.eq_ignore_ascii_case("warc-date") {
                        warc_date.clear();
                        warc_date.push_str(val);
                    } else if key.eq_ignore_ascii_case("warc-record-id") {
                        warc_record_id.clear();
                        warc_record_id.push_str(val.trim_matches(['<', '>']));
                    } else if key.eq_ignore_ascii_case("content-length") {
                        content_length = val.parse::<usize>().unwrap_or(0);
                    }
                }
            }

            if header_overflow {
                // Not a WARC header block; resync on the next "WARC/1.x" line.
                self.skipped_records += 1;
                continue;
            }
            if content_length == 0 {
                continue;
            }

            let conversion = warc_type == "conversion";
            let wanted = !warc_uri.is_empty()
                && match self.mode {
                    WarcMode::Warc => warc_type == "response",
                    WarcMode::Wet => conversion,
                    WarcMode::Auto => conversion || warc_type == "response",
                };
            if !wanted {
                // warcinfo / request / metadata / revisit: not needed, do not allocate or copy.
                self.skip_bytes(content_length)?;
                continue;
            }
            if content_length > MAX_WARC_RECORD_BYTES {
                self.skip_bytes(content_length)?;
                self.skipped_records += 1;
                continue;
            }

            if let Some(tld_rejected) = self.filter.rejection(&warc_uri) {
                if let Some(body_len) = self.skip_filtered_payload(content_length, conversion)? {
                    self.records_seen_early += 1;
                    self.bytes_filtered_early += body_len as u64;
                    if tld_rejected {
                        self.tld_filtered_early += 1;
                    } else {
                        self.host_filtered_early += 1;
                    }
                }
                continue;
            }

            // Read exact payload bytes
            let mut payload = vec![0u8; content_length];
            self.reader.read_exact(&mut payload)?;

            if conversion {
                let text = String::from_utf8_lossy(&payload).into_owned();
                let title = text
                    .lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(|line| truncate_at_char_boundary(line, 120).to_string());
                return Ok(Some(RawRecord {
                    url: warc_uri,
                    warc_record_id,
                    warc_date,
                    html_or_text: text,
                    is_html: false,
                    title,
                }));
            }

            // Split HTTP headers and body
            let scan = &payload[..payload.len().min(MAX_HTTP_HEADER_BYTES)];
            let Some(start) = http_body_start(scan) else {
                self.skipped_records += 1;
                continue;
            };
            let header_str = String::from_utf8_lossy(&payload[..start]);
            let first_line = header_str.lines().next().unwrap_or("");
            if first_line.contains("200") {
                let html_str = String::from_utf8_lossy(&payload[start..]).into_owned();
                return Ok(Some(RawRecord {
                    url: warc_uri,
                    warc_record_id,
                    warc_date,
                    html_or_text: html_str,
                    is_html: true,
                    title: None,
                }));
            }
        }
    }
}

fn http_body_start(scan: &[u8]) -> Option<usize> {
    for i in 0..scan.len().saturating_sub(3) {
        if scan[i..i + 4] == *b"\r\n\r\n" {
            return Some(i + 4);
        }
        if scan[i..i + 2] == *b"\n\n" {
            return Some(i + 2);
        }
    }
    None
}

/// Reads JSONL records: each line is `{"url": "...", "html": "...", ...}`.
pub fn parse_jsonl_line(line: &str) -> Option<RawRecord> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let val: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let obj = val.as_object()?;

    let url = obj
        .get("url")
        .or_else(|| obj.get("canonical_url"))
        .and_then(|v| v.as_str())?
        .to_string();

    let (content, is_html) = if let Some(h) = obj.get("html").and_then(|v| v.as_str()) {
        (h.to_string(), true)
    } else {
        let t = obj
            .get("text")
            .or_else(|| obj.get("content"))
            .and_then(|v| v.as_str())?;
        (t.to_string(), false)
    };

    let title = obj
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let warc_record_id = obj
        .get("warc_record_id")
        .and_then(|v| v.as_str())
        .unwrap_or("urn:uuid:jsonl-record")
        .to_string();
    let warc_date = obj
        .get("warc_date")
        .and_then(|v| v.as_str())
        .unwrap_or("2026-11-28T00:00:00Z")
        .to_string();

    Some(RawRecord {
        url,
        warc_record_id,
        warc_date,
        html_or_text: content,
        is_html,
        title,
    })
}

// ─── Sharded Ingest Engine & Lorelake Commit ───────────────────────────────────────

/// Ingestion configuration.
#[derive(Clone, Debug)]
pub struct IngestConfig {
    /// Suffix for sovereign ingest (e.g. `".au"` for Tier 1 sovereign ingest).
    pub tld: Option<String>,
    /// Host allowlist (e.g. for Tier 2 ranked hosts).
    pub host_allowlist: Option<HashSet<String>>,
    /// Number of deterministic shards (`crawl_shard_{0..N-1}`).
    pub n_shards: usize,
    /// Ref name prefix, default `"crawl_shard"`.
    pub shard_prefix: String,
}

impl Default for IngestConfig {
    fn default() -> Self {
        Self {
            tld: None,
            host_allowlist: None,
            n_shards: 4,
            shard_prefix: "crawl_shard".to_string(),
        }
    }
}

/// Statistics collected during corpus ingest.
#[derive(Clone, Debug, Default)]
pub struct IngestStats {
    pub raw_bytes_processed: u64,
    pub raw_html_bytes_dropped: u64,
    pub docs_seen: u64,
    pub docs_tld_filtered: u64,
    pub docs_host_filtered: u64,
    pub docs_simhash_deduped: u64,
    pub docs_indexed: u64,
    /// WARC records skipped as malformed/oversized by the reader (see `WarcStreamReader::skipped_records`).
    pub warc_records_skipped: u64,
    /// Records whose extraction panicked and were skipped (defence in depth; should stay 0).
    pub docs_extract_panicked: u64,
    /// Input lines/records dropped as unparseable (e.g. bad JSONL).
    pub input_records_malformed: u64,
    /// Stage timers (ns): all of process_record; extract_html incl. simhash; Bm25 build + lake commit.
    pub ns_process_total: u64,
    pub ns_extract: u64,
    pub ns_flush: u64,
    pub lxs3_bytes: u64,
    pub metadata_bytes: u64,
    pub elapsed_ms: u64,
}

/// A sharded corpus committed into Lorelake.
pub struct ShardedCorpus {
    pub lake: Lorelake,
    pub stats: IngestStats,
    pub shard_refs: Vec<String>,
}

impl ShardedCorpus {
    /// Seal this sharded corpus to disk durably via `seal_to_dir`.
    pub fn seal_to(&self, dir: &Path) -> io::Result<SealReport> {
        seal_to_dir(&self.lake, dir)
    }

    /// Publish all shard refs and chunks to an S3-compatible endpoint via `iotadb::s3_loop::publish`.
    pub fn publish_to_s3(
        &self,
        client: &crate::s3_loop::Client,
        out_stats: &mut crate::s3_loop::Stats,
    ) -> io::Result<Vec<crate::s3_loop::PublishReport>> {
        let mut reports = Vec::new();
        for ref_name in &self.shard_refs {
            let report = crate::s3_loop::publish(client, &self.lake, ref_name, out_stats)?;
            reports.push(report);
        }
        Ok(reports)
    }
}

/// A streaming ingester that processes records one by one without buffering raw HTML in memory,
/// committing immutable LXS3 and metadata segments to Lorelake in batches.
pub struct StreamingIngester {
    pub config: IngestConfig,
    pub batch_docs: usize,
    pub max_docs: Option<usize>,
    pub lake: Lorelake,
    pub stats: IngestStats,
    pub simhash_filter: SimHashFilter,
    pub tld_filter: Option<String>,
    pub shard_buckets: Vec<Vec<(DocMetadataRecord, String)>>,
    pub shard_doc_offsets: Vec<u64>,
    pub batch_docs_accumulated: usize,
    pub shard_refs: Vec<String>,
}

impl StreamingIngester {
    /// Create a new streaming ingester.
    ///
    /// If `existing_lake` is provided (e.g. from an existing sealed directory with `--resume`),
    /// existing shard heads are preserved and new doc_ids continue monotonically.
    pub fn new(
        config: IngestConfig,
        batch_docs: usize,
        max_docs: Option<usize>,
        existing_lake: Option<Lorelake>,
    ) -> Self {
        let n_shards = config.n_shards.max(1);
        let mut shard_refs = Vec::with_capacity(n_shards);
        for shard_idx in 0..n_shards {
            shard_refs.push(format!("{}_{shard_idx}", config.shard_prefix));
        }

        let mut shard_doc_offsets = vec![0u64; n_shards];
        let mut lake = match existing_lake {
            Some(l) => {
                for (shard_idx, ref_name) in shard_refs.iter().enumerate() {
                    let mut max_id: Option<u64> = None;
                    let mut curr = l.resolve_ref(ref_name);
                    let mut visited = std::collections::HashSet::new();
                    while let Some(v_hash) = curr {
                        if !visited.insert(v_hash.clone()) {
                            break;
                        }
                        if let Some(v) = l.get_version(&v_hash) {
                            for seg in &v.toc {
                                if seg.kind == IndexKind::Lex && seg.zone.rows > 0 {
                                    max_id =
                                        Some(max_id.map_or(seg.zone.max, |m| m.max(seg.zone.max)));
                                }
                            }
                            curr = v.parents.first().cloned();
                        } else {
                            break;
                        }
                    }
                    if let Some(m) = max_id {
                        let local_id = m & 0xFFFF_FFFF;
                        shard_doc_offsets[shard_idx] = local_id + 1;
                    }
                }
                l
            }
            None => Lorelake::new(16 * 1024, 64 * 1024, 256 * 1024),
        };
        // Corpus metadata is an immutable batch, not a small editable ontology row.
        // A 256-byte CDC target produced thousands of separately fsynced files per MB.
        // Apply the same policy to new batches after resume; old chunks stay untouched.
        lake.chunk_size = (16 * 1024, 64 * 1024, 256 * 1024);

        let tld_filter = config.tld.as_deref().map(normalize_tld);

        Self {
            config,
            batch_docs: batch_docs.max(1),
            max_docs,
            lake,
            stats: IngestStats::default(),
            simhash_filter: SimHashFilter::new(),
            tld_filter,
            shard_buckets: vec![Vec::new(); n_shards],
            shard_doc_offsets,
            batch_docs_accumulated: 0,
            shard_refs,
        }
    }

    /// Process a single raw record. Returns false if `max_docs` limit is reached.
    pub fn process_record(&mut self, rec: RawRecord) -> bool {
        let t0 = Instant::now();
        let keep_going = self.process_record_inner(rec);
        self.stats.ns_process_total += t0.elapsed().as_nanos() as u64;
        keep_going
    }

    fn process_record_inner(&mut self, rec: RawRecord) -> bool {
        self.stats.docs_seen += 1;
        let raw_len = rec.html_or_text.len() as u64;
        self.stats.raw_bytes_processed += raw_len;

        // Canonicalise URL
        let Some((canonical_url, canonical_host)) = canonicalize_url(&rec.url) else {
            return true;
        };

        // TLD filter check
        if let Some(ref tld) = self.tld_filter {
            if !canonical_host.ends_with(tld) && !canonical_host.eq(&tld[1..]) {
                self.stats.docs_tld_filtered += 1;
                return true;
            }
        }

        // Host allowlist check
        if let Some(ref allowlist) = self.config.host_allowlist {
            if !allowlist.contains(&canonical_host) {
                self.stats.docs_host_filtered += 1;
                return true;
            }
        }

        // Extract clean text (immediately dropping raw HTML)
        let extracted = if rec.is_html {
            self.stats.raw_html_bytes_dropped += raw_len;
            // extract_html is pure, so a panic in it (a bug on hostile input) costs only this
            // record: skip it, count it, and keep the WARC going instead of crash-looping.
            let t_ex = Instant::now();
            let extracted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                extract_html(
                    &rec.html_or_text,
                    &canonical_url,
                    &canonical_host,
                    &rec.warc_record_id,
                    &rec.warc_date,
                )
            }));
            self.stats.ns_extract += t_ex.elapsed().as_nanos() as u64;
            let Ok(mut doc) = extracted else {
                self.stats.docs_extract_panicked += 1;
                eprintln!(
                    "warning: extract_html panicked; skipped record {} ({})",
                    rec.warc_record_id, canonical_url
                );
                return true;
            };
            if let Some(t) = rec.title {
                doc.title = t;
            }
            doc
        } else {
            let t_ex = Instant::now();
            let mut hasher = Sha256::new();
            hasher.update(rec.html_or_text.as_bytes());
            let content_sha256 = format!("{:x}", hasher.finalize());
            let excerpt = make_excerpt(&rec.html_or_text);
            let simhash = compute_simhash(&rec.html_or_text);
            self.stats.ns_extract += t_ex.elapsed().as_nanos() as u64;
            ExtractedDoc {
                canonical_url,
                canonical_host: canonical_host.clone(),
                title: rec.title.unwrap_or_else(|| "Plain Text".to_string()),
                clean_text: rec.html_or_text,
                excerpt,
                content_sha256,
                warc_record_id: rec.warc_record_id,
                warc_date: rec.warc_date,
                simhash,
            }
        };

        // 64-bit SimHash near-duplicate suppression (Hamming distance <= 3) via 4-band LSH
        if self
            .simhash_filter
            .check_or_insert(extracted.simhash, &extracted.canonical_url)
            .is_some()
        {
            self.stats.docs_simhash_deduped += 1;
            return true;
        }

        // Deterministic shard selection: FNV-1a hash of canonical_host
        let n_shards = self.config.n_shards.max(1);
        let shard_idx = (crate::guard::fnv1a32(canonical_host.as_bytes()) as usize) % n_shards;
        let local_doc_idx =
            self.shard_doc_offsets[shard_idx] + self.shard_buckets[shard_idx].len() as u64;

        // Global deterministic doc_id encoding: (shard_idx << 32) | local_doc_idx
        let global_doc_id = ((shard_idx as u64) << 32) | local_doc_idx;

        let indexed_text = format!("{} {}", extracted.title, extracted.clean_text);

        let meta = DocMetadataRecord {
            doc_id: global_doc_id,
            canonical_url: extracted.canonical_url,
            content_sha256: extracted.content_sha256,
            warc_record_id: extracted.warc_record_id,
            warc_date: extracted.warc_date,
            title: extracted.title,
            excerpt: extracted.excerpt,
        };

        self.shard_buckets[shard_idx].push((meta, indexed_text));
        self.stats.docs_indexed += 1;
        self.batch_docs_accumulated += 1;

        if self.batch_docs_accumulated >= self.batch_docs {
            self.flush_batch();
        }

        if let Some(max) = self.max_docs {
            if self.stats.docs_indexed >= max as u64 {
                return false;
            }
        }

        true
    }

    /// Flush the current batch to Lorelake.
    pub fn flush_batch(&mut self) {
        if self.batch_docs_accumulated == 0 {
            return;
        }
        let t_fl = Instant::now();
        for shard_idx in 0..self.shard_buckets.len() {
            if self.shard_buckets[shard_idx].is_empty() {
                continue;
            }
            let bucket = std::mem::take(&mut self.shard_buckets[shard_idx]);
            let ref_name = &self.shard_refs[shard_idx];

            let docs_for_index = bucket.iter().map(|(m, text)| (m.doc_id, text.as_str()));
            let bindex = Bm25Index::build(docs_for_index);
            let lxs3_bytes = bindex.segment_bytes();
            self.stats.lxs3_bytes += lxs3_bytes.len() as u64;

            let zone = LexBm25Segment::open(&lxs3_bytes)
                .map(|s| s.zone())
                .unwrap_or(PartitionStats {
                    min: 0,
                    max: 0,
                    rows: bindex.n_docs(),
                });

            let records: Vec<DocMetadataRecord> = bucket.into_iter().map(|(m, _)| m).collect();
            let count = records.len() as u64;
            let metadata_tsv = encode_metadata_tsv(&records);
            self.stats.metadata_bytes += metadata_tsv.len() as u64;

            let indexes = [IndexInput {
                kind: IndexKind::Lex,
                bytes: &lxs3_bytes,
                zone,
            }];

            self.lake.commit_indexed(ref_name, &metadata_tsv, &indexes);
            self.shard_doc_offsets[shard_idx] += count;
        }
        self.stats.ns_flush += t_fl.elapsed().as_nanos() as u64;
        self.batch_docs_accumulated = 0;
    }

    /// Finish ingest, flushing any pending batch and ensuring empty markers exist for unused shards.
    pub fn finish(mut self) -> ShardedCorpus {
        // Final index writes are part of total processing too; otherwise subtracting ns_flush
        // in the CLI hides filter/dedup time whenever the last batch flushes here.
        let t_flush = Instant::now();
        self.flush_batch();
        self.stats.ns_process_total += t_flush.elapsed().as_nanos() as u64;
        for ref_name in &self.shard_refs {
            if self.lake.resolve_ref(ref_name).is_none() {
                self.lake.commit_indexed(ref_name, b"", &[]);
            }
        }
        ShardedCorpus {
            lake: self.lake,
            stats: self.stats,
            shard_refs: self.shard_refs,
        }
    }
}

/// Ingest an iterator of raw records, shard deterministically, extract clean text,
/// build deterministic `LXS3` segments per shard, and commit into Lorelake.
pub fn ingest_records<I: IntoIterator<Item = RawRecord>>(
    records: I,
    config: &IngestConfig,
) -> ShardedCorpus {
    let t0 = Instant::now();
    let mut ingester = StreamingIngester::new(config.clone(), 25_000, None, None);
    for rec in records {
        if !ingester.process_record(rec) {
            break;
        }
    }
    let mut corpus = ingester.finish();
    corpus.stats.elapsed_ms = t0.elapsed().as_millis() as u64;
    corpus
}

// ─── Multi-Segment Sharded LXS3 Search Serving ────────────────────────────────────

/// Manifest-only compaction statistics. Chunks are deliberately not garbage-collected.
#[derive(Debug, serde::Serialize)]
pub struct CompactionReport {
    pub manifests_before: usize,
    pub manifests_after: usize,
    pub bytes_before: usize,
    pub bytes_after: usize,
}

/// Strictly validate a sealed lake before publishing a replacement snapshot.
/// The legacy loader skips malformed/dangling entries; reload and compaction must not.
pub fn validate_lake_dir(dir: &std::path::Path) -> io::Result<Lorelake> {
    validate_lake_dir_mode(dir)
}

/// Strict read-only live-ref snapshot for dedicated query/coordinator nodes.
pub fn validate_search_lake_dir(dir: &std::path::Path) -> io::Result<Lorelake> {
    let refs = std::fs::read(dir.join("refs"))?;
    let manifest = std::fs::metadata(dir.join("manifests"))?;
    let lake = crate::load_search_from_dir(dir)?
        .ok_or_else(|| io::Error::other("missing lake manifests"))?;
    let after = std::fs::metadata(dir.join("manifests"))?;
    if refs != std::fs::read(dir.join("refs"))?
        || manifest.len() != after.len()
        || manifest.modified()? != after.modified()?
    {
        return Err(io::Error::other("lake changed during reload; retry"));
    }
    Ok(lake)
}
fn validate_lake_dir_mode(dir: &std::path::Path) -> io::Result<Lorelake> {
    let raw = std::fs::read_to_string(dir.join("manifests"))?;
    let mut versions = std::collections::BTreeMap::new();
    for line in raw.lines().filter(|l| !l.is_empty()) {
        let (hash, version) = crate::s3_loop::manifest_from_tsv(line)
            .ok_or_else(|| io::Error::other("malformed lake manifest"))?;
        if version.content_hash() != hash {
            return Err(io::Error::other("manifest hash mismatch"));
        }
        versions.insert(hash, version);
    }
    let refs_text = std::fs::read_to_string(dir.join("refs"))?;
    for line in refs_text.lines().filter(|l| !l.is_empty()) {
        let (_, hash) = line
            .split_once('\t')
            .ok_or_else(|| io::Error::other("malformed lake ref"))?;
        if !versions.contains_key(hash) {
            return Err(io::Error::other("dangling lake ref"));
        }
    }
    let lake = crate::load_from_dir(64, 256, 1024, dir)?
        .ok_or_else(|| io::Error::other("missing lake manifests"))?;
    for version in versions.values() {
        for parent in &version.parents {
            if !versions.contains_key(parent) {
                return Err(io::Error::other("missing lake ancestor"));
            }
        }
        for hash in version
            .chunk_hashes
            .iter()
            .chain(version.toc.iter().map(|s| &s.hash))
        {
            // Preserve the disk-backed loader's O(manifest + filenames), zero-corpus-
            // bytes reload. Payload hashes are checked by read_chunk_into on access.
            if !lake.has_chunk(hash) {
                return Err(io::Error::other("missing lake chunk"));
            }
        }
    }
    if std::fs::read_to_string(dir.join("refs"))? != refs_text
        || std::fs::read_to_string(dir.join("manifests"))? != raw
    {
        return Err(io::Error::other("lake changed during reload; retry"));
    }
    Ok(lake)
}

/// Flatten linear lexical batch histories into one parentless manifest per ref,
/// preserving every metadata chunk and index TOC in traversal order. Non-lexical
/// and merge histories retain all ancestors. Run offline with writers stopped.
pub fn compact_lake_dir(dir: &std::path::Path) -> io::Result<CompactionReport> {
    compact_lake_dir_with(dir, &mut crate::durable_fs::RealFs)
}
fn compact_lake_dir_with<F: crate::durable_fs::FsOps>(
    dir: &std::path::Path,
    fs: &mut F,
) -> io::Result<CompactionReport> {
    let lake = validate_lake_dir(dir)?;
    let before = std::fs::read_to_string(dir.join("manifests"))?;
    let mut pending = Vec::new();
    let mut live = std::collections::BTreeMap::new();
    let mut refs = std::collections::BTreeMap::new();
    for name in lake.list_refs() {
        let head = lake
            .resolve_ref(&name)
            .ok_or_else(|| io::Error::other("missing ref"))?;
        let mut chain = Vec::new();
        let mut cursor = Some(head.clone());
        let mut visited = std::collections::HashSet::new();
        while let Some(hash) = cursor {
            if !visited.insert(hash.clone()) {
                return Err(io::Error::other("cyclic manifest ancestry"));
            }
            let version = lake
                .get_version(&hash)
                .ok_or_else(|| io::Error::other("missing ancestor"))?;
            chain.push(version);
            cursor = version.parents.first().cloned();
        }
        if chain.iter().all(|v| v.parents.len() <= 1)
            && chain
                .iter()
                .any(|v| v.toc.iter().any(|s| s.kind == IndexKind::Lex))
        {
            let flattened = crate::Version {
                parents: Vec::new(),
                chunk_hashes: chain
                    .iter()
                    .flat_map(|v| v.chunk_hashes.iter().cloned())
                    .collect(),
                total_bytes: chain.iter().map(|v| v.total_bytes).sum(),
                toc: chain.iter().flat_map(|v| v.toc.iter().cloned()).collect(),
            };
            let hash = flattened.content_hash();
            refs.insert(name, hash.clone());
            live.insert(hash, flattened);
        } else {
            refs.insert(name, head.clone());
            pending.push(head);
        }
    }
    if let Some((version, _)) = crate::ontology_manifest::read_file(dir)? {
        pending.push(version);
    }
    while let Some(hash) = pending.pop() {
        if live.contains_key(&hash) {
            continue;
        }
        let version = lake
            .get_version(&hash)
            .ok_or_else(|| io::Error::other("missing live version"))?;
        pending.extend(version.parents.iter().cloned());
        live.insert(hash, version.clone());
    }
    let after: String = live
        .iter()
        .map(|(h, v)| crate::s3_loop::manifest_to_tsv(h, v))
        .collect();
    let mut dirty = std::collections::BTreeSet::new();
    // Three durable phases: old refs always resolve, even if power fails between
    // the two index-file renames. No chunk files are deleted.
    let union = format!("{before}\n{after}");
    let refs_text: String = refs
        .iter()
        .map(|(n, h)| format!("{}\t{h}\n", crate::esc(n)))
        .collect();
    for (name, bytes) in [
        ("manifests", union.as_bytes()),
        ("refs", refs_text.as_bytes()),
        ("manifests", after.as_bytes()),
    ] {
        crate::durable_fs::write_file_staged(
            fs,
            &dir.join(name),
            bytes,
            crate::durable_fs::Defect::None,
            &mut dirty,
        )?;
        crate::durable_fs::sync_dirs(fs, &mut dirty, crate::durable_fs::Defect::None)?;
    }
    Ok(CompactionReport {
        manifests_before: before.lines().count(),
        manifests_after: live.len(),
        bytes_before: before.len(),
        bytes_after: after.len(),
    })
}

/// A ranked search hit returned from sharded `LXS3` search.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ShardedSearchResult {
    pub doc_id: u64,
    pub score: f32,
    pub canonical_url: String,
    pub title: String,
    pub excerpt: String,
    pub content_sha256: String,
    pub warc_record_id: String,
    pub warc_date: String,
    pub shard: String,
}

fn wanted_metadata(
    line: &[u8],
    wanted: &std::collections::HashSet<u64>,
) -> Option<DocMetadataRecord> {
    let id = std::str::from_utf8(line.split(|b| *b == b'\t').next()?)
        .ok()?
        .parse::<u64>()
        .ok()?;
    if !wanted.contains(&id) {
        return None;
    }
    decode_metadata_tsv(line).into_iter().next()
}

/// The ref a shard's term directory is committed under. The `lexdir:` prefix keeps it out of the
/// `crawl_shard` collection the catalog and the shard walk enumerate.
#[must_use]
pub fn term_dir_ref(shard_ref: &str) -> String {
    format!("lexdir:{shard_ref}")
}

/// The ref a shard's contiguous posting pack is committed under — `lexpost:` for the same reason
/// [`term_dir_ref`] uses `lexdir:`: it must not appear in the shard walk.
#[must_use]
pub fn post_pack_ref(shard_ref: &str) -> String {
    format!("lexpost:{shard_ref}")
}

/// Bucket count for one shard's pack: the term directory's own bucket count when the shard has a
/// current one (it already sized the vocabulary), otherwise a fixed power of two.
#[must_use]
pub fn pack_bucket_count(distinct_terms_upper_bound: u64) -> u32 {
    crate::term_dir::bucket_count_for(distinct_terms_upper_bound as usize)
}

/// Build (or rebuild) the contiguous posting pack for one shard ref and commit it to `lake`.
///
/// This pass reads every `LXS3` segment of the shard's history ONCE, spills the postings into
/// bounded-FD partition files under `tmp_dir` (at most [`crate::posting_pack::MAX_OPEN_SPILLS`]
/// open files at a time), then writes one contiguous run per term. It writes only new chunks and
/// one new ref — no existing chunk or manifest is rewritten.
pub fn build_shard_posting_pack(
    lake: &mut Lorelake,
    shard_ref: &str,
    tmp_dir: &std::path::Path,
) -> io::Result<crate::posting_pack::BuiltPack> {
    let segments = read_shard_segments(lake, shard_ref, &|hash| {
        let mut bytes = Vec::new();
        if lake.read_chunk_into(hash, &mut bytes) {
            return Ok(bytes);
        }
        Err(io::Error::other("missing or corrupt search chunk"))
    })?;
    commit_shard_posting_pack(lake, shard_ref, &segments, tmp_dir)
}

/// Build the pack over already-read segments and commit it under [`post_pack_ref`].
pub fn commit_shard_posting_pack(
    lake: &mut Lorelake,
    shard_ref: &str,
    segments: &ShardSegments,
    tmp_dir: &std::path::Path,
) -> io::Result<crate::posting_pack::BuiltPack> {
    // The term directory, when it is bound to this head, already sized the shard's distinct
    // vocabulary; reuse its bucket count directly instead of summing per-segment term counts
    // across segments (which over-counts repeated terms and inflates the bucket count).
    let bucket_count = lake
        .resolve_ref(&term_dir_ref(shard_ref))
        .and_then(|dir_head| lake.get_version(&dir_head).cloned())
        .and_then(|version| {
            version
                .toc
                .iter()
                .find(|s| s.kind == IndexKind::TermDir)
                .map(|s| s.hash.clone())
        })
        .and_then(|top_hash| {
            let mut bytes = Vec::new();
            lake.read_chunk_into(&top_hash, &mut bytes).then_some(bytes)
        })
        .and_then(|bytes| crate::term_dir::TermDirectory::from_bytes(&bytes))
        .filter(|d| {
            d.head == segments.head && d.bucket_count > 0 && d.bucket_count.is_power_of_two()
        })
        .map(|d| d.bucket_count)
        .unwrap_or_else(|| {
            let upper_bound: u64 = segments
                .segments
                .iter()
                .map(|(_, b)| b.len() as u64 / 64)
                .sum::<u64>()
                .max(1);
            pack_bucket_count(upper_bound)
        });
    let built = crate::posting_pack::build_checked(
        &segments.head,
        segments
            .segments
            .iter()
            .map(|(hash, bytes)| (hash.clone(), bytes.as_slice())),
        bucket_count,
        tmp_dir,
    )?;

    let mut chunks: Vec<Vec<u8>> =
        Vec::with_capacity(1 + built.buckets.len() + built.pack_chunks.len());
    chunks.push(built.top.clone());
    chunks.extend(built.buckets.iter().cloned());
    chunks.extend(built.pack_chunks.iter().cloned());
    let inputs: Vec<crate::IndexInput<'_>> = chunks
        .iter()
        .map(|bytes| crate::IndexInput {
            kind: IndexKind::PostPack,
            bytes: bytes.as_slice(),
            zone: crate::partition::PartitionStats {
                min: 0,
                max: 0,
                rows: 0,
            },
        })
        .collect();
    let version_hash = lake.commit_indexed(&post_pack_ref(shard_ref), b"", &inputs);
    let version = lake
        .get_version(&version_hash)
        .ok_or_else(|| io::Error::other("posting pack version missing after commit"))?;
    let hashes: Vec<String> = version
        .toc
        .iter()
        .filter(|s| s.kind == IndexKind::PostPack)
        .map(|s| s.hash.clone())
        .collect();
    let bucket_count = built.directory.bucket_count as usize;
    if hashes.len() != 1 + bucket_count + built.pack_chunks.len() {
        return Err(io::Error::other(
            "posting pack commit did not file every chunk",
        ));
    }
    let mut directory = built.directory.clone();
    directory.buckets = hashes[1..1 + bucket_count].to_vec();
    directory.pack_chunks = hashes[1 + bucket_count..].to_vec();
    Ok(crate::posting_pack::BuiltPack {
        top: built.top,
        buckets: built.buckets,
        pack_chunks: built.pack_chunks,
        directory,
        pack_bytes: built.pack_bytes,
        directory_bytes: built.directory_bytes,
        distinct_terms: built.distinct_terms,
        postings: built.postings,
    })
}

/// Health probe for `/lake/stats`: per shard ref, whether a posting pack exists and whether it is
/// bound to the shard's CURRENT head. A shard that reports `bound_to_current_head: false` after an
/// ingest is the operator's signal to re-run `iotadb-corpus-ingest --build-postpack`.
pub struct ShardPackState {
    pub shard: String,
    pub pack_present: bool,
    pub bound_to_current_head: bool,
}

#[must_use]
pub fn posting_pack_health(lake: &Lorelake, shard_prefix: &str) -> Vec<ShardPackState> {
    let mut out = Vec::new();
    for shard in lake
        .list_refs()
        .into_iter()
        .filter(|r| r.starts_with(shard_prefix))
    {
        let Some(head) = lake.resolve_ref(&shard) else {
            continue;
        };
        let Some(pack_head) = lake.resolve_ref(&post_pack_ref(&shard)) else {
            out.push(ShardPackState {
                shard,
                pack_present: false,
                bound_to_current_head: false,
            });
            continue;
        };
        let present_and_current = lake
            .get_version(&pack_head)
            .and_then(|v| {
                v.toc
                    .iter()
                    .find(|s| s.kind == IndexKind::PostPack)
                    .map(|s| s.hash.clone())
            })
            .map(|top_hash| {
                let mut bytes = Vec::new();
                lake.read_chunk_into(&top_hash, &mut bytes)
                    && crate::posting_pack::PackDirectory::from_bytes(&bytes)
                        .is_some_and(|d| d.head == head)
            })
            .unwrap_or(false);
        out.push(ShardPackState {
            shard,
            pack_present: true,
            bound_to_current_head: present_and_current,
        });
    }
    out
}

/// Build (or rebuild) the term-addressed directory for one shard ref and commit it to `lake`.
///
/// This is the one pass that reads every `LXS3` segment of the shard's history; after it, a search
/// resolves its segments through the directory and reads only those. The directory is bound to the
/// head it was built for — a later commit moves the head and the directory stops being used until
/// it is rebuilt, so a stale directory can never answer for a lake it was not built from.
pub fn build_shard_term_directory(
    lake: &mut Lorelake,
    shard_ref: &str,
) -> io::Result<crate::term_dir::TermDirectory> {
    let segments = read_shard_segments(lake, shard_ref, &|hash| {
        let mut bytes = Vec::new();
        if lake.read_chunk_into(hash, &mut bytes) {
            return Ok(bytes);
        }
        Err(io::Error::other("missing or corrupt search chunk"))
    })?;
    commit_shard_term_directory(lake, shard_ref, &segments)
}

/// One shard's `LXS3` segments, in the order the shard's history walk yields them — the order a
/// search's `segment_locations` uses, which is what a directory's segment table is bound to.
pub struct ShardSegments {
    /// The shard head the walk started from.
    pub head: String,
    /// `(chunk hash, segment bytes)`.
    pub segments: Vec<(String, Vec<u8>)>,
}

/// Read one shard's segments. `read_chunk` exists for the cold-start case (a chunk that is not
/// resident and has to come from S3); a resident or backed lake reads through the closure's own
/// `read_chunk_into`.
pub fn read_shard_segments(
    lake: &Lorelake,
    shard_ref: &str,
    read_chunk: &dyn Fn(&str) -> io::Result<Vec<u8>>,
) -> io::Result<ShardSegments> {
    let head = lake
        .resolve_ref(shard_ref)
        .ok_or_else(|| io::Error::other("missing shard ref"))?;
    let mut locations: Vec<String> = Vec::new();
    let mut curr = Some(head.clone());
    let mut visited = std::collections::HashSet::new();
    while let Some(version_hash) = curr {
        if !visited.insert(version_hash.clone()) {
            break;
        }
        let Some(version) = lake.get_version(&version_hash) else {
            break;
        };
        for seg in &version.toc {
            if seg.kind == IndexKind::Lex {
                locations.push(seg.hash.clone());
            }
        }
        curr = version.parents.first().cloned();
    }
    let mut segments = Vec::with_capacity(locations.len());
    for hash in locations {
        let bytes = read_chunk(&hash)?;
        segments.push((hash, bytes));
    }
    Ok(ShardSegments { head, segments })
}

/// Build the directory over already-read segments and commit it under [`term_dir_ref`].
pub fn commit_shard_term_directory(
    lake: &mut Lorelake,
    shard_ref: &str,
    segments: &ShardSegments,
) -> io::Result<crate::term_dir::TermDirectory> {
    let built = crate::term_dir::build(
        &segments.head,
        segments
            .segments
            .iter()
            .map(|(hash, bytes)| (hash.clone(), bytes.as_slice())),
    )
    .ok_or_else(|| io::Error::other("a segment could not be opened; term directory refused"))?;

    let mut chunks: Vec<Vec<u8>> = Vec::with_capacity(1 + built.buckets.len());
    chunks.push(built.top);
    chunks.extend(built.buckets);
    let inputs: Vec<crate::IndexInput<'_>> = chunks
        .iter()
        .map(|bytes| crate::IndexInput {
            kind: IndexKind::TermDir,
            bytes: bytes.as_slice(),
            zone: crate::partition::PartitionStats {
                min: 0,
                max: 0,
                rows: 0,
            },
        })
        .collect();
    let version_hash = lake.commit_indexed(&term_dir_ref(shard_ref), b"", &inputs);
    let version = lake
        .get_version(&version_hash)
        .ok_or_else(|| io::Error::other("term directory version missing after commit"))?;
    // The top chunk declares its bucket chunks by content hash; the version's TOC must agree.
    // A disagreement means the store names chunks differently than the directory assumed —
    // refuse to publish a self-inconsistent directory rather than let a reader trust it.
    let toc_buckets: Vec<String> = version
        .toc
        .iter()
        .filter(|s| s.kind == IndexKind::TermDir)
        .skip(1)
        .map(|s| s.hash.clone())
        .collect();
    if toc_buckets != built.directory.buckets {
        return Err(io::Error::other(
            "committed bucket hashes disagree with the directory's declared hashes",
        ));
    }
    Ok(built.directory)
}

/// Health probe for `/lake/stats`: per shard ref, whether a term directory exists and whether it
/// is bound to the shard's CURRENT head (the binding lives in the directory's top chunk, so this
/// reads one small chunk per existing directory). A shard that reports `current: false` after an
/// ingest is the operator's signal to re-run `iotadb-corpus-ingest --build-termdir` — until then
/// every search on it silently pays the full walk again.
pub struct ShardDirectoryState {
    pub shard: String,
    pub directory_present: bool,
    pub bound_to_current_head: bool,
}

#[must_use]
pub fn term_directory_health(lake: &Lorelake, shard_prefix: &str) -> Vec<ShardDirectoryState> {
    let mut out = Vec::new();
    for shard in lake
        .list_refs()
        .into_iter()
        .filter(|r| r.starts_with(shard_prefix))
    {
        let Some(head) = lake.resolve_ref(&shard) else {
            continue;
        };
        let Some(dir_head) = lake.resolve_ref(&term_dir_ref(&shard)) else {
            out.push(ShardDirectoryState {
                shard,
                directory_present: false,
                bound_to_current_head: false,
            });
            continue;
        };
        let present_and_current = lake
            .get_version(&dir_head)
            .and_then(|v| {
                v.toc
                    .iter()
                    .find(|s| s.kind == IndexKind::TermDir)
                    .map(|s| s.hash.clone())
            })
            .map(|top_hash| {
                let mut bytes = Vec::new();
                lake.read_chunk_into(&top_hash, &mut bytes)
                    && crate::term_dir::TermDirectory::from_bytes(&bytes)
                        .is_some_and(|d| d.head == head)
            })
            .unwrap_or(false);
        out.push(ShardDirectoryState {
            shard,
            directory_present: true,
            bound_to_current_head: present_and_current,
        });
    }
    out
}

/// The ref a shard's doc-id metadata index is committed under. The `lexdoc:` prefix keeps it
/// out of the `crawl_shard` collection the catalog and the shard walk enumerate, exactly as
/// `lexdir:` and `lexpost:` do.
#[must_use]
pub fn doc_index_ref(shard_ref: &str) -> String {
    format!("lexdoc:{shard_ref}")
}

/// Health probe for `/lake/stats`: per shard ref, whether a doc-id index exists and whether it
/// is bound to the shard's CURRENT head. A shard that reports `bound_to_current_head: false`
/// after an ingest is the operator's signal to re-run `iotadb-corpus-ingest --build-docindex`.
pub struct ShardDocIndexState {
    pub shard: String,
    pub index_present: bool,
    pub bound_to_current_head: bool,
}

#[must_use]
pub fn doc_index_health(lake: &Lorelake, shard_prefix: &str) -> Vec<ShardDocIndexState> {
    let mut out = Vec::new();
    for shard in lake
        .list_refs()
        .into_iter()
        .filter(|r| r.starts_with(shard_prefix))
    {
        let Some(head) = lake.resolve_ref(&shard) else {
            continue;
        };
        let Some(index_head) = lake.resolve_ref(&doc_index_ref(&shard)) else {
            out.push(ShardDocIndexState {
                shard,
                index_present: false,
                bound_to_current_head: false,
            });
            continue;
        };
        let present_and_current = lake
            .get_version(&index_head)
            .and_then(|v| {
                v.toc
                    .iter()
                    .find(|s| s.kind == IndexKind::DocIndex)
                    .map(|s| s.hash.clone())
            })
            .map(|top_hash| {
                let mut bytes = Vec::new();
                lake.read_chunk_into(&top_hash, &mut bytes)
                    && crate::doc_index::DocIndexTop::from_bytes(&bytes)
                        .is_some_and(|t| t.head == head)
            })
            .unwrap_or(false);
        out.push(ShardDocIndexState {
            shard,
            index_present: true,
            bound_to_current_head: present_and_current,
        });
    }
    out
}

/// Read a shard's committed doc-index top chunk, if it exists and parses.
fn read_doc_index(lake: &Lorelake, shard_ref: &str) -> Option<crate::doc_index::DocIndexTop> {
    let index_head = lake.resolve_ref(&doc_index_ref(shard_ref))?;
    let version = lake.get_version(&index_head)?;
    let top = version.toc.iter().find(|s| s.kind == IndexKind::DocIndex)?;
    let mut bytes = Vec::new();
    if !lake.read_chunk_into(&top.hash, &mut bytes) {
        return None;
    }
    crate::doc_index::DocIndexTop::from_bytes(&bytes)
}

/// Accumulates one metadata row across chunk boundaries while the doc index is built.
///
/// A row is contiguous in the shard's metadata stream, so it is enough to remember where it
/// started and how long it is: the entry continues into the following chunk ordinals until
/// `len` bytes have been read. Counting parts in a fixed array instead capped a row at two
/// chunks, which silently left out every longer row (38% of the deployed 6M lake's rows).
#[derive(Default)]
struct RowAccumulator {
    /// First `(chunk ordinal, offset)` of the row.
    start: Option<(u32, u32)>,
    /// Total bytes of the row so far.
    len: u64,
    overflow: bool,
    line: Vec<u8>,
}

impl RowAccumulator {
    fn push(&mut self, chunk: u32, offset: u32, len: u32) {
        if self.start.is_none() {
            self.start = Some((chunk, offset));
        }
        self.len += u64::from(len);
        if self.len > u64::from(u32::MAX) {
            self.overflow = true;
        }
    }
}

/// Build (or rebuild) the doc-id metadata index for one shard ref and commit it under
/// [`doc_index_ref`].
///
/// This pass reads every metadata chunk of the shard's history ONCE and writes only new
/// chunks and one new ref — no existing chunk or manifest is rewritten. A shard whose index
/// is already bound to its current head is left untouched, so a repeated run is a no-op.
///
/// **Memory, measured at 6M (deployed Tier-1 lake, 2026-12-09).** Process RSS during the build
/// was ~4.0 GB, and that is the loaded manifest (5400 versions, 522 MB of TSV on disk expanded
/// into `Version` values), not this pass; the per-shard delta was 30-43 MB, dominated by the
/// top chunk (one 32-byte metadata-chunk hash per chunk in the shard's history: ~30 MB per
/// shard here). The 500k-lake figure quoted when this landed (448 KiB delta across four
/// shards) is a small lake: do not extrapolate it to 6M. Report `rss_delta_kb` beside
/// `vm_hwm_kb`, and read `vm_hwm_kb` as a process high-water mark that the manifest load may
/// already have reached.
pub fn build_shard_doc_index(
    lake: &mut Lorelake,
    shard_ref: &str,
) -> io::Result<crate::doc_index::DocIndexTop> {
    let head = lake
        .resolve_ref(shard_ref)
        .ok_or_else(|| io::Error::other("missing shard ref"))?;
    if let Some(existing) = read_doc_index(lake, shard_ref) {
        if existing.head == head {
            return Ok(existing);
        }
    }
    let mut chunks: Vec<String> = Vec::new();
    // doc id -> Some(address) when indexable, None when the id must fall back to the scan
    // (a row that straddles more chunks than the entry can name, an undecodable row, or a
    // duplicate id whose last-wins value the scan's early exit makes order-dependent).
    let mut rows: std::collections::HashMap<u64, Option<crate::doc_index::DocEntry>> =
        std::collections::HashMap::new();
    let mut curr = Some(head.clone());
    let mut visited = std::collections::HashSet::new();
    while let Some(version_hash) = curr {
        if !visited.insert(version_hash.clone()) {
            break;
        }
        let Some(version) = lake.get_version(&version_hash) else {
            break;
        };
        // The same zone gate the metadata scan applies: only a version whose Lex segment's
        // doc-id zone covers an id can ever yield that id's row. Indexing a row the scan
        // would skip would make the index find metadata the scan reports as absent.
        let zones: Vec<(u64, u64)> = version
            .toc
            .iter()
            .filter(|s| s.kind == IndexKind::Lex && s.zone.rows > 0)
            .map(|s| (s.zone.min, s.zone.max))
            .collect();
        let mut acc = RowAccumulator::default();
        for hash in &version.chunk_hashes {
            let ordinal = u32::try_from(chunks.len())
                .map_err(|_| io::Error::other("doc index chunk table exceeds u32"))?;
            let mut bytes = Vec::new();
            if !lake.read_chunk_into(hash, &mut bytes) {
                return Err(io::Error::other("missing or corrupt metadata chunk"));
            }
            chunks.push(hash.clone());
            let mut at = 0usize;
            while at < bytes.len() {
                let end = bytes[at..]
                    .iter()
                    .position(|b| *b == b'\n')
                    .map_or(bytes.len(), |p| at + p + 1);
                let len = end - at;
                let offset = u32::try_from(at)
                    .map_err(|_| io::Error::other("metadata chunk exceeds u32 offsets"))?;
                let len32 = u32::try_from(len)
                    .map_err(|_| io::Error::other("metadata row exceeds u32 length"))?;
                acc.push(ordinal, offset, len32);
                // Keep at most 8 MiB + 1 of the row: more than that is unindexable anyway,
                // and the cap keeps a damaged stream from growing without bound.
                if acc.line.len() <= 8 * 1024 * 1024 {
                    acc.line.extend_from_slice(&bytes[at..end]);
                }
                at = end;
                if bytes[end - 1] == b'\n' {
                    index_row(&mut rows, std::mem::take(&mut acc), &zones);
                }
            }
        }
        // The scan reads a trailing unterminated row after the chunk loop; index it the same.
        if acc.start.is_some() || !acc.line.is_empty() {
            index_row(&mut rows, acc, &zones);
        }
        curr = version.parents.first().cloned();
    }
    let entries: Vec<(u64, crate::doc_index::DocEntry)> = rows
        .into_iter()
        .filter_map(|(id, entry)| entry.map(|e| (id, e)))
        .collect();
    let built = crate::doc_index::build(&head, chunks, entries);
    let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(1 + built.buckets.len());
    buffers.push(built.top);
    buffers.extend(built.buckets);
    let inputs: Vec<crate::IndexInput<'_>> = buffers
        .iter()
        .map(|bytes| crate::IndexInput {
            kind: IndexKind::DocIndex,
            bytes: bytes.as_slice(),
            zone: crate::partition::PartitionStats {
                min: 0,
                max: 0,
                rows: 0,
            },
        })
        .collect();
    let version_hash = lake.commit_indexed(&doc_index_ref(shard_ref), b"", &inputs);
    let version = lake
        .get_version(&version_hash)
        .ok_or_else(|| io::Error::other("doc index version missing after commit"))?;
    let toc_chunks: Vec<String> = version
        .toc
        .iter()
        .filter(|s| s.kind == IndexKind::DocIndex)
        .map(|s| s.hash.clone())
        .collect();
    if toc_chunks.is_empty() {
        return Err(io::Error::other("doc index commit filed no chunks"));
    }
    let toc_buckets: Vec<String> = toc_chunks.iter().skip(1).cloned().collect();
    if toc_buckets != built.index.buckets.iter_hex().collect::<Vec<String>>() {
        return Err(io::Error::other(
            "committed bucket hashes disagree with the doc index's declared hashes",
        ));
    }
    Ok(built.index)
}

/// Classify one accumulated metadata row into the doc-index map.
fn index_row(
    rows: &mut std::collections::HashMap<u64, Option<crate::doc_index::DocEntry>>,
    acc: RowAccumulator,
    zones: &[(u64, u64)],
) {
    let Some(tab) = acc.line.iter().position(|b| *b == b'\t') else {
        return;
    };
    let Some(id) = std::str::from_utf8(&acc.line[..tab])
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return;
    };
    if !zones.iter().any(|(lo, hi)| *lo <= id && id <= *hi) {
        return;
    }
    // A second row for the same id makes the answer depend on the scan's early exit, so the
    // id is marked unindexable rather than guessed.
    if rows.insert(id, None).is_some() {
        return;
    }
    let decoded = decode_metadata_tsv(&acc.line);
    let addressable = !acc.overflow
        && acc.len <= crate::doc_index::MAX_ROW_BYTES as u64
        && acc.line.len() <= crate::doc_index::MAX_ROW_BYTES
        && acc.start.is_some()
        && decoded.len() == 1
        && decoded[0].doc_id == id;
    if !addressable {
        rows.insert(id, None);
        return;
    }
    let (chunk, offset) = acc.start.unwrap_or((0, 0));
    rows.insert(
        id,
        Some(crate::doc_index::DocEntry::span(
            chunk,
            offset,
            acc.len as u32,
        )),
    );
}

/// Resolve the segments a query must read through the shards' term directories.
///
/// `None` — meaning "walk every segment" — unless EVERY ref in `ref_spans` carries a directory
/// that is bound to the head this walk resolved and whose segment table matches the walk exactly.
/// A partial or stale answer is never used: a directory that named one segment too few would make
/// a search miss hits, which is worse than the scan it replaces.
fn addressed_plan(
    lake: &Lorelake,
    read_chunk: &dyn Fn(&str) -> io::Result<Vec<u8>>,
    ref_spans: &[(String, String, usize, usize)],
    segment_locations: &[(String, String)],
    term_refs: &[&str],
    memory: &mut SearchMemoryStats,
) -> Result<Option<(crate::lex_bm25::Bm25CorpusStats, Vec<bool>)>, &'static str> {
    if ref_spans.is_empty() {
        return Ok(None);
    }
    // Classify the refs first — absent vs partial is a property of the REF set, decided before
    // any chunk is read, so the reported reason never depends on iteration order.
    let mut present = 0usize;
    for (ref_name, _, _, _) in ref_spans {
        if lake.resolve_ref(&term_dir_ref(ref_name)).is_some() {
            present += 1;
        }
    }
    if present == 0 {
        return Err(FALLBACK_NO_DIRECTORY);
    }
    if present < ref_spans.len() {
        return Err(FALLBACK_PARTIAL_DIRECTORY);
    }
    // Now verify: the first failing ref (in walk order) names the reason.
    let mut n_docs = 0usize;
    let mut total_tokens = 0u64;
    let mut df: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut candidates = vec![false; segment_locations.len()];
    for (ref_name, head, start, len) in ref_spans {
        let dir_head = lake
            .resolve_ref(&term_dir_ref(ref_name))
            .ok_or(FALLBACK_NO_DIRECTORY)?;
        let Some(version) = lake.get_version(&dir_head) else {
            return Err(FALLBACK_DIRECTORY_DAMAGED);
        };
        let dirs: Vec<&crate::IndexSegment> = version
            .toc
            .iter()
            .filter(|s| s.kind == IndexKind::TermDir)
            .collect();
        let Some(top) = dirs.first() else {
            return Err(FALLBACK_DIRECTORY_DAMAGED);
        };
        let Ok(top_bytes) = read_chunk(&top.hash) else {
            return Err(FALLBACK_DIRECTORY_DAMAGED);
        };
        memory.directory_chunk_reads += 1;
        memory.directory_bytes_read += top_bytes.len() as u64;
        let Some(directory) = crate::term_dir::TermDirectory::from_bytes(&top_bytes) else {
            return Err(FALLBACK_DIRECTORY_DAMAGED);
        };
        if &directory.head != head {
            return Err(FALLBACK_STALE_HEAD);
        }
        if directory.segments.len() != *len || dirs.len() != 1 + directory.bucket_count as usize {
            return Err(FALLBACK_SEGMENT_TABLE_MISMATCH);
        }
        for (i, stat) in directory.segments.iter().enumerate() {
            if stat.hash != segment_locations[start + i].0 {
                return Err(FALLBACK_SEGMENT_TABLE_MISMATCH);
            }
        }
        // A self-describing top chunk declares its bucket hashes; when it does, the TOC must
        // agree — a positional swap or a stale TOC is damage, not an answer. The first
        // revision's empty list stays accepted (TOC order only).
        if directory.buckets.iter().any(|b| !b.is_empty()) {
            for (i, declared) in directory.buckets.iter().enumerate() {
                if declared.is_empty() {
                    continue;
                }
                let Some(toc_bucket) = dirs.get(1 + i) else {
                    return Err(FALLBACK_DIRECTORY_DAMAGED);
                };
                if toc_bucket.hash != *declared {
                    return Err(FALLBACK_DIRECTORY_DAMAGED);
                }
            }
        }
        n_docs += directory.n_docs as usize;
        total_tokens += directory.total_tokens;
        let mut seen = std::collections::HashSet::new();
        for term in term_refs {
            let key = term.to_lowercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            let term_key = crate::term_dir::term_key(term);
            let Some(bucket) = dirs.get(1 + directory.bucket_of(&term_key)) else {
                return Err(FALLBACK_DIRECTORY_DAMAGED);
            };
            let Ok(bucket_bytes) = read_chunk(&bucket.hash) else {
                return Err(FALLBACK_DIRECTORY_DAMAGED);
            };
            memory.directory_chunk_reads += 1;
            memory.directory_bytes_read += bucket_bytes.len() as u64;
            // Parse the bucket EXPLICITLY and treat a parse failure as damage. A binary search
            // over unvalidated bytes can miss a PRESENT term — a narrower result set reported
            // as success with fallback_reason=null, the one defect this path must never have.
            let Some(bucket) = crate::term_dir::Bucket::from_bytes(&bucket_bytes) else {
                return Err(FALLBACK_DIRECTORY_DAMAGED);
            };
            match bucket.lookup(&term_key) {
                Some((count, ordinals)) => {
                    // The bucket entry holds the SHARD's document frequency; the corpus df is
                    // the sum over shards. Accumulate — an insert here would let the last
                    // shard's df silently replace the corpus's, and every score would follow it.
                    *df.entry(key).or_insert(0usize) += count as usize;
                    for ordinal in ordinals {
                        // A bucket ordinal outside this directory's own segment table is a
                        // content problem: the bucket and the top chunk's segment table
                        // disagree. Fall back to the walk — never panic the search worker.
                        if (ordinal as usize) >= *len {
                            return Err(FALLBACK_DIRECTORY_DAMAGED);
                        }
                        candidates[start + ordinal as usize] = true;
                    }
                }
                None => {
                    // The bucket parsed and is strictly sorted, so a miss is a trustworthy
                    // absence: the term is genuinely not in this shard. A df another shard
                    // already contributed must stand.
                    df.entry(key).or_insert(0usize);
                }
            }
        }
    }
    Ok(Some((
        crate::lex_bm25::Bm25CorpusStats::from_parts(n_docs, total_tokens, df),
        candidates,
    )))
}

/// Reconstruct every hit's metadata through the shards' doc-id indexes.
///
/// `Err(reason)` means the index cannot answer this whole request and the caller must scan:
/// a missing, partial, stale, mismatched or damaged index, or one hit with no addressable row.
/// It never returns a partial map, so a caller can never mix addressed and scanned rows and
/// believe the result is complete.
fn doc_index_lookup(
    lake: &Lorelake,
    s3_client: Option<&crate::s3_loop::Client>,
    ref_spans: &[(String, String, usize, usize)],
    shard_versions: &[(String, String)],
    hits: &[(u64, f32)],
    memory: &mut SearchMemoryStats,
) -> Result<std::collections::HashMap<u64, (DocMetadataRecord, String)>, &'static str> {
    if ref_spans.is_empty() {
        return Err(FALLBACK_DOC_NO_INDEX);
    }
    let read_chunk = |hash: &str| -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if lake.read_chunk_into(hash, &mut bytes) {
            return Ok(bytes);
        }
        if let Some(client) = s3_client {
            return crate::s3_loop::fetch_chunk(client, hash);
        }
        Err(io::Error::other("missing or corrupt doc-index chunk"))
    };
    let read_range = |hash: &str, offset: u64, len: usize| -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if lake.read_chunk_range(hash, offset, len, &mut bytes) {
            return Ok(bytes);
        }
        if let Some(client) = s3_client {
            let whole = crate::s3_loop::fetch_chunk(client, hash)?;
            let start = usize::try_from(offset).ok().filter(|s| *s <= whole.len());
            let Some(start) = start else {
                return Err(io::Error::other("doc-index range out of bounds"));
            };
            let end = start
                .checked_add(len)
                .filter(|e| *e <= whole.len())
                .ok_or_else(|| io::Error::other("doc-index range out of bounds"))?;
            return Ok(whole[start..end].to_vec());
        }
        Err(io::Error::other("missing or corrupt doc-index chunk"))
    };

    let mut present = 0usize;
    for (ref_name, _, _, _) in ref_spans {
        if lake.resolve_ref(&doc_index_ref(ref_name)).is_some() {
            present += 1;
        }
    }
    if present == 0 {
        return Err(FALLBACK_DOC_NO_INDEX);
    }
    if present < ref_spans.len() {
        return Err(FALLBACK_DOC_PARTIAL);
    }

    // The metadata chunk table the walk resolved, per ref, as (first ordinal, version) runs.
    // A hit's ordinal is checked against the run that covers it WHEN IT IS READ: an index whose
    // table disagrees with the head can never serve a wrong row, and the check costs
    // O(versions), not O(chunks). (One top carries ~a million chunk hashes on the deployed lake.)
    let mut histories: std::collections::HashMap<&str, Vec<(usize, &crate::Version)>> =
        std::collections::HashMap::new();
    for (ref_name, version_hash) in shard_versions {
        let version = lake.get_version(version_hash).ok_or(FALLBACK_DOC_DAMAGED)?;
        let base = histories
            .get(ref_name.as_str())
            .and_then(|runs| runs.last())
            .map_or(0, |(base, v)| base + v.chunk_hashes.len());
        histories
            .entry(ref_name.as_str())
            .or_default()
            .push((base, version));
    }
    let history_hash = |ref_name: &str, ordinal: usize| -> Option<&str> {
        let runs = histories.get(ref_name)?;
        let at = runs
            .partition_point(|(base, _)| *base <= ordinal)
            .checked_sub(1)?;
        let (base, version) = runs[at];
        version.chunk_hashes.get(ordinal - base).map(String::as_str)
    };
    let mut ref_by_shard: std::collections::HashMap<usize, &str> = std::collections::HashMap::new();
    for (ref_name, _, _, _) in ref_spans {
        let Some(shard_idx) = ref_name
            .rsplit_once('_')
            .and_then(|(_, n)| n.parse::<usize>().ok())
        else {
            return Err(FALLBACK_DOC_NO_INDEX);
        };
        if ref_by_shard.insert(shard_idx, ref_name.as_str()).is_some() {
            return Err(FALLBACK_DOC_NO_INDEX);
        }
    }

    // A top's table is ~30 MB on the deployed lake; a search needs one metadata chunk hash per
    // row part and one bucket hash per hit. Read those by byte range, never the whole chunk.
    let top_range = |hash: &str, offset: u64, len: usize| -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        if lake.read_chunk_range(hash, offset, len, &mut bytes) {
            return Some(bytes);
        }
        let whole = read_chunk(hash).ok()?;
        let start = usize::try_from(offset).ok()?;
        let end = start.checked_add(len)?;
        whole.get(start..end).map(<[u8]>::to_vec)
    };

    // (bucket chunk hashes in TOC order, top header, top chunk hash) per ref.
    let mut tops: std::collections::HashMap<
        &str,
        (Vec<String>, crate::doc_index::TopHeader, String),
    > = std::collections::HashMap::new();
    for (ref_name, head, _, _) in ref_spans {
        let index_head = lake
            .resolve_ref(&doc_index_ref(ref_name))
            .ok_or(FALLBACK_DOC_NO_INDEX)?;
        let Some(version) = lake.get_version(&index_head) else {
            return Err(FALLBACK_DOC_DAMAGED);
        };
        let toc: Vec<&crate::IndexSegment> = version
            .toc
            .iter()
            .filter(|s| s.kind == IndexKind::DocIndex)
            .collect();
        let Some(top) = toc.first() else {
            return Err(FALLBACK_DOC_DAMAGED);
        };
        let mut header_bytes = 0usize;
        let Some(header) = crate::doc_index::TopHeader::read(&mut |offset, len| {
            let bytes = top_range(&top.hash, offset, len)?;
            header_bytes += bytes.len();
            Some(bytes)
        }) else {
            return Err(FALLBACK_DOC_DAMAGED);
        };
        memory.doc_index_bytes_read += header_bytes as u64;
        if header.head != *head {
            return Err(FALLBACK_DOC_STALE_HEAD);
        }
        if toc.len() != 1 + header.bucket_count as usize {
            return Err(FALLBACK_DOC_TABLE_MISMATCH);
        }
        let buckets: Vec<String> = toc.iter().skip(1).map(|s| s.hash.clone()).collect();
        tops.insert(ref_name.as_str(), (buckets, header, top.hash.clone()));
    }

    let mut out = std::collections::HashMap::with_capacity(hits.len());
    for (doc_id, _) in hits {
        let shard_idx = (*doc_id >> 32) as usize;
        let ref_name = *ref_by_shard.get(&shard_idx).ok_or(FALLBACK_DOC_NO_ENTRY)?;
        let (buckets, header, top_hash) = tops.get(ref_name).ok_or(FALLBACK_DOC_NO_INDEX)?;
        let bucket_ordinal = crate::doc_index::bucket_of(*doc_id, header.bucket_count);
        let bucket_hash = {
            let at = header
                .bucket_at(bucket_ordinal)
                .ok_or(FALLBACK_DOC_DAMAGED)?;
            let raw = top_range(top_hash, at, 32).ok_or(FALLBACK_DOC_DAMAGED)?;
            memory.doc_index_range_reads += 1;
            memory.doc_index_bytes_read += raw.len() as u64;
            crate::doc_index::hex32(&raw)
        };
        // The bucket table is verified for the bucket actually used, against the TOC.
        if buckets.get(bucket_ordinal) != Some(&bucket_hash) {
            return Err(FALLBACK_DOC_DAMAGED);
        }
        let bucket_bytes = read_chunk(&bucket_hash).map_err(|_| FALLBACK_DOC_DAMAGED)?;
        memory.doc_index_chunk_reads += 1;
        memory.doc_index_bytes_read += bucket_bytes.len() as u64;
        let bucket =
            crate::doc_index::DocBucket::from_bytes(&bucket_bytes).ok_or(FALLBACK_DOC_DAMAGED)?;
        let entry = bucket.lookup(*doc_id).ok_or(FALLBACK_DOC_NO_ENTRY)?;
        let mut row = Vec::with_capacity(entry.len() as usize);
        let mut remaining = entry.len as usize;
        let mut ordinal = entry.chunk as usize;
        let mut offset = u64::from(entry.offset);
        while remaining > 0 {
            let at = header.chunk_at(ordinal).ok_or(FALLBACK_DOC_DAMAGED)?;
            let raw = top_range(top_hash, at, 32).ok_or(FALLBACK_DOC_DAMAGED)?;
            memory.doc_index_range_reads += 1;
            memory.doc_index_bytes_read += raw.len() as u64;
            let hash = crate::doc_index::hex32(&raw);
            // The ordinal is checked against the head's own history when it is read: the
            // table is never trusted wholesale, and never materialised wholesale either.
            if history_hash(ref_name, ordinal) != Some(hash.as_str()) {
                return Err(FALLBACK_DOC_TABLE_MISMATCH);
            }
            match read_range(&hash, offset, remaining) {
                Ok(part) => {
                    memory.doc_index_range_reads += 1;
                    memory.doc_index_bytes_read += part.len() as u64;
                    row.extend_from_slice(&part);
                    remaining = 0;
                }
                // The row crosses this chunk's end: read the chunk whole, take the rest of
                // it, and continue at offset 0 of the next ordinal in the table.
                Err(_) => {
                    let whole = read_chunk(&hash).map_err(|_| FALLBACK_DOC_DAMAGED)?;
                    let begin = usize::try_from(offset).map_err(|_| FALLBACK_DOC_DAMAGED)?;
                    if begin >= whole.len() {
                        return Err(FALLBACK_DOC_DAMAGED);
                    }
                    let take = (whole.len() - begin).min(remaining);
                    memory.doc_index_chunk_reads += 1;
                    memory.doc_index_bytes_read += take as u64;
                    row.extend_from_slice(&whole[begin..begin + take]);
                    remaining -= take;
                    ordinal += 1;
                    offset = 0;
                }
            }
        }
        let mut decoded = decode_metadata_tsv(&row);
        if decoded.len() != 1 || decoded[0].doc_id != *doc_id {
            return Err(FALLBACK_DOC_DAMAGED);
        }
        out.insert(*doc_id, (decoded.remove(0), ref_name.to_string()));
    }
    Ok(out)
}

/// The metadata walk: every version of every shard whose Lex zones cover a wanted id, every
/// metadata chunk of it, every row split out. This is the path the doc-id index replaces, kept
/// verbatim as the fallback so the index can never change an answer.
fn scan_hit_metadata(
    lake: &Lorelake,
    read_chunk: &dyn Fn(&str) -> io::Result<Vec<u8>>,
    shard_versions: &[(String, String)],
    version_zones: &[Vec<(u64, u64)>],
    hits: &[(u64, f32)],
    memory: &mut SearchMemoryStats,
) -> io::Result<std::collections::HashMap<u64, (DocMetadataRecord, String)>> {
    let mut doc_metadata: std::collections::HashMap<u64, (DocMetadataRecord, String)> =
        std::collections::HashMap::new();
    let wanted: std::collections::HashSet<u64> = hits.iter().map(|(id, _)| *id).collect();
    'versions: for ((ref_name, version_hash), zones) in shard_versions.iter().zip(version_zones) {
        // Only a version holding a Lex segment whose doc-id zone covers a wanted id can hold its row.
        if !wanted
            .iter()
            .any(|id| zones.iter().any(|(lo, hi)| lo <= id && id <= hi))
        {
            continue;
        }
        let version = lake
            .get_version(version_hash)
            .ok_or_else(|| io::Error::other("missing metadata version"))?;
        let mut line = Vec::new();
        for hash in &version.chunk_hashes {
            let bytes = read_chunk(hash)?;
            memory.metadata_chunk_reads += 1;
            memory.peak_metadata_chunk_bytes = memory.peak_metadata_chunk_bytes.max(bytes.len());
            for part in bytes.split_inclusive(|b| *b == b'\n') {
                if line.len().saturating_add(part.len()) > 8 * 1024 * 1024 {
                    return Err(io::Error::other("metadata row exceeds 8 MiB"));
                }
                line.extend_from_slice(part);
                if part.last() == Some(&b'\n') {
                    if let Some(record) = wanted_metadata(&line, &wanted) {
                        doc_metadata.insert(record.doc_id, (record, ref_name.clone()));
                    }
                    line.clear();
                }
            }
            if doc_metadata.len() == wanted.len() {
                memory.metadata_records_retained =
                    memory.metadata_records_retained.max(doc_metadata.len());
                break 'versions;
            }
        }
        if let Some(record) = wanted_metadata(&line, &wanted) {
            doc_metadata.insert(record.doc_id, (record, ref_name.clone()));
        }
        memory.metadata_records_retained = memory.metadata_records_retained.max(doc_metadata.len());
    }
    Ok(doc_metadata)
}

/// Execute a multi-segment `LXS3` BM25 search across sharded segments in Lorelake.
///
/// Can query local resident/backed chunks or lazy cold-started S3 chunks via `s3_client`.
pub fn search_sharded_lake(
    lake: &Lorelake,
    collection_or_prefix: &str,
    query: &str,
    limit: usize,
    s3_client: Option<&crate::s3_loop::Client>,
) -> io::Result<Vec<ShardedSearchResult>> {
    search_sharded_lake_measured(
        lake,
        collection_or_prefix,
        query,
        limit,
        s3_client,
        &mut SearchMemoryStats::default(),
    )
}

/// The reasons a search walks every segment instead of dereferencing a term directory.
/// Surfaced on `SearchMemoryStats::fallback_reason`, the `/lake/search` response and the server
/// log — a fallback is correct but slow, and it must never be silent.
pub const FALLBACK_NO_DIRECTORY: &str = "no-directory";
pub const FALLBACK_PARTIAL_DIRECTORY: &str = "partial-directory";
pub const FALLBACK_STALE_HEAD: &str = "stale-head";
pub const FALLBACK_SEGMENT_TABLE_MISMATCH: &str = "segment-table-mismatch";
pub const FALLBACK_DIRECTORY_DAMAGED: &str = "directory-damaged";

/// The reasons a search fell back from the contiguous posting pack. A pack answers an UNFILTERED
/// query; a metadata-filtered query still resolves through the term directory, so it never
/// reports one of these.
pub const FALLBACK_PACK_NO_PACK: &str = "no-pack";
pub const FALLBACK_PACK_PARTIAL: &str = "partial-pack";
pub const FALLBACK_PACK_STALE_HEAD: &str = "pack-stale-head";
pub const FALLBACK_PACK_SEGMENT_TABLE_MISMATCH: &str = "pack-segment-table-mismatch";
pub const FALLBACK_PACK_DAMAGED: &str = "pack-damaged";

/// The reasons a search fell back from the doc-id metadata index. The index only accelerates
/// hit reconstruction; every one of these falls back to the metadata scan, never to a
/// narrower answer.
pub const FALLBACK_DOC_NO_INDEX: &str = "no-doc-index";
pub const FALLBACK_DOC_PARTIAL: &str = "partial-doc-index";
pub const FALLBACK_DOC_STALE_HEAD: &str = "doc-index-stale-head";
pub const FALLBACK_DOC_TABLE_MISMATCH: &str = "doc-index-table-mismatch";
pub const FALLBACK_DOC_DAMAGED: &str = "doc-index-damaged";
pub const FALLBACK_DOC_NO_ENTRY: &str = "doc-index-no-entry";

/// Answer an unfiltered query from the shards' contiguous posting packs.
///
/// `None` when there is no shard to search at all. `Err(reason)` when the pack cannot be used and
/// the caller must fall back — a pack that named one segment too few, or one run too few, would
/// make a search miss hits, which is worse than the walk it replaces.
///
/// What this reads: one top chunk per shard, one bucket chunk per query term per shard, and then
/// exactly the byte range of each term's run. It never opens an `LXS3` segment.
fn pack_search(
    lake: &Lorelake,
    s3_client: Option<&crate::s3_loop::Client>,
    ref_spans: &[(String, String, usize, usize)],
    segment_locations: &[(String, String)],
    term_refs: &[&str],
    limit: usize,
    memory: &mut SearchMemoryStats,
) -> Result<Option<Vec<(u64, f32)>>, &'static str> {
    if ref_spans.is_empty() {
        return Ok(None);
    }
    let mut present = 0usize;
    for (ref_name, _, _, _) in ref_spans {
        if lake.resolve_ref(&post_pack_ref(ref_name)).is_some() {
            present += 1;
        }
    }
    if present == 0 {
        return Err(FALLBACK_PACK_NO_PACK);
    }
    if present < ref_spans.len() {
        return Err(FALLBACK_PACK_PARTIAL);
    }
    let read_chunk = |hash: &str| -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if lake.read_chunk_into(hash, &mut bytes) {
            return Ok(bytes);
        }
        if let Some(client) = s3_client {
            return crate::s3_loop::fetch_chunk(client, hash);
        }
        Err(io::Error::other("missing or corrupt pack chunk"))
    };
    let read_range = |hash: &str, offset: u64, len: usize| -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if lake.read_chunk_range(hash, offset, len, &mut bytes) {
            return Ok(bytes);
        }
        if let Some(client) = s3_client {
            let whole = crate::s3_loop::fetch_chunk(client, hash)?;
            let start = usize::try_from(offset).ok().filter(|s| *s <= whole.len());
            let Some(start) = start else {
                return Err(io::Error::other("pack range out of bounds"));
            };
            let end = start
                .checked_add(len)
                .filter(|e| *e <= whole.len())
                .ok_or_else(|| io::Error::other("pack range out of bounds"))?;
            return Ok(whole[start..end].to_vec());
        }
        Err(io::Error::other("missing or corrupt pack chunk"))
    };

    let mut n_docs = 0usize;
    let mut total_tokens = 0u64;
    let mut df: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut per_term: Vec<Vec<(u64, u32, u32)>> = vec![Vec::new(); term_refs.len()];
    for (ref_name, head, start, len) in ref_spans {
        let pack_head = lake
            .resolve_ref(&post_pack_ref(ref_name))
            .ok_or(FALLBACK_PACK_NO_PACK)?;
        let Some(version) = lake.get_version(&pack_head) else {
            return Err(FALLBACK_PACK_DAMAGED);
        };
        let toc: Vec<&crate::IndexSegment> = version
            .toc
            .iter()
            .filter(|s| s.kind == IndexKind::PostPack)
            .collect();
        let Some(top) = toc.first() else {
            return Err(FALLBACK_PACK_DAMAGED);
        };
        let Ok(top_bytes) = read_chunk(&top.hash) else {
            return Err(FALLBACK_PACK_DAMAGED);
        };
        memory.pack_chunk_reads += 1;
        memory.pack_bytes_read += top_bytes.len() as u64;
        let Some(directory) = crate::posting_pack::PackDirectory::from_bytes(&top_bytes) else {
            return Err(FALLBACK_PACK_DAMAGED);
        };
        if &directory.head != head {
            return Err(FALLBACK_PACK_STALE_HEAD);
        }
        if directory.segments.len() != *len
            || toc.len() != 1 + directory.bucket_count as usize + directory.pack_chunks.len()
            || start
                .checked_add(*len)
                .is_none_or(|end| end > segment_locations.len())
        {
            return Err(FALLBACK_PACK_SEGMENT_TABLE_MISMATCH);
        }
        for (i, stat) in directory.segments.iter().enumerate() {
            if stat.hash != segment_locations[start + i].0 {
                return Err(FALLBACK_PACK_SEGMENT_TABLE_MISMATCH);
            }
        }
        n_docs += directory.n_docs as usize;
        total_tokens += directory.total_tokens;
        // A repeated query term is READ once and SCORED once per occurrence. The scan's union
        // fold iterates `terms` verbatim, so `cyclone cyclone` contributes its score twice
        // (with df counted once); the pack must mirror that exactly, or a duplicate query gives
        // the pack path half the scan's score - the M-A review finding.
        let mut first_for_key: std::collections::HashMap<String, usize> =
            std::collections::HashMap::new();
        for (term_idx, term) in term_refs.iter().enumerate() {
            let key = term.to_lowercase();
            if let Some(&first) = first_for_key.get(&key) {
                per_term[term_idx] = per_term[first].clone();
                continue;
            }
            first_for_key.insert(key.clone(), term_idx);
            let pack_key = crate::posting_pack::pack_key(term);
            let bucket_ordinal = directory.bucket_of(&pack_key);
            let Some(bucket) = toc.get(1 + bucket_ordinal) else {
                return Err(FALLBACK_PACK_DAMAGED);
            };
            let Ok(bucket_bytes) = read_chunk(&bucket.hash) else {
                return Err(FALLBACK_PACK_DAMAGED);
            };
            memory.pack_chunk_reads += 1;
            memory.pack_bytes_read += bucket_bytes.len() as u64;
            let Some(parsed) = crate::posting_pack::PackBucket::from_bytes(&bucket_bytes) else {
                return Err(FALLBACK_PACK_DAMAGED);
            };
            let Some(entry) = parsed.lookup(&pack_key) else {
                df.entry(key).or_insert(0usize);
                continue;
            };
            // The pack chunk address comes from the version's TOC, in the order the commit filed
            // them (top, buckets, packs) — the top chunk's own hash fields are filled by the lake
            // only after it has named the chunks, exactly as the term directory's are.
            let Some(pack_segment) =
                toc.get(1 + directory.bucket_count as usize + entry.chunk as usize)
            else {
                return Err(FALLBACK_PACK_DAMAGED);
            };
            let chunk_hash = &pack_segment.hash;
            let Ok(run) = read_range(chunk_hash, u64::from(entry.offset), entry.len as usize)
            else {
                return Err(FALLBACK_PACK_DAMAGED);
            };
            memory.pack_range_reads += 1;
            memory.pack_bytes_read += run.len() as u64;
            if crate::posting_pack::run_crc(&run) != entry.crc {
                return Err(FALLBACK_PACK_DAMAGED);
            }
            let Some(postings) = crate::posting_pack::decode_run(&run, entry.n) else {
                return Err(FALLBACK_PACK_DAMAGED);
            };
            *df.entry(key).or_insert(0usize) += entry.n as usize;
            per_term[term_idx].extend(postings);
        }
    }
    // Shards hold disjoint doc-id ranges, so sorting by doc id is the whole union.
    for list in per_term.iter_mut() {
        list.sort_unstable_by_key(|(doc, _, _)| *doc);
    }
    // The scorer, identical to `Bm25Searcher::search_filtered`'s union fold: corpus idf, corpus
    // avgdl, raw document length, contributions accumulated in query-term order.
    let n = n_docs.max(1) as f32;
    let avgdl = if n_docs == 0 {
        1.0
    } else {
        total_tokens as f32 / n_docs as f32
    };
    let mut scores: std::collections::HashMap<u64, f32> = std::collections::HashMap::new();
    for (term_idx, term) in term_refs.iter().enumerate() {
        let hits = &per_term[term_idx];
        let term_df = df.get(&term.to_lowercase()).copied().unwrap_or(hits.len());
        let idf = bm25::idf(term_df as f32, n).max(0.0);
        if idf == 0.0 {
            continue;
        }
        for (doc_id, tf, dl) in hits {
            let s = crate::lex_bm25::bm25_term_score(*tf as f32, *dl as f32, avgdl, idf);
            scores
                .entry(*doc_id)
                .and_modify(|acc| *acc += s)
                .or_insert(s);
        }
    }
    let mut out: Vec<(u64, f32)> = scores.into_iter().collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out.truncate(limit);
    Ok(Some(out))
}

/// Algorithmic working-set measurements, excluding the caller's resident lake.
#[derive(Default, Debug)]
pub struct SearchMemoryStats {
    pub peak_segment_bytes: usize,
    pub peak_metadata_chunk_bytes: usize,
    pub metadata_records_retained: usize,
    pub segment_reads: usize,
    /// Metadata chunks opened to fill the hits (and the metadata filter).
    pub metadata_chunk_reads: usize,
    /// Bytes of `LXS3` segment read by the search (both passes).
    pub segment_bytes_read: u64,
    /// Term-directory chunks opened by the addressed path (top chunk + one bucket per query term).
    pub directory_chunk_reads: usize,
    /// Bytes of term-directory chunk read by the addressed path.
    pub directory_bytes_read: u64,
    /// Whether this search resolved its segments through a term directory instead of walking
    /// every segment of every version.
    pub addressed: bool,
    /// Why the search walked every segment instead of using a term directory. `None` when the
    /// addressed path was taken, or when there was no shard to search at all. A fallback is
    /// correct but slow, so it is never silent: the server logs it and the /lake/search
    /// response carries it.
    pub fallback_reason: Option<&'static str>,
    /// Whether this search answered from the contiguous posting packs.
    pub pack: bool,
    /// Pack chunks opened (one top chunk per shard, one bucket chunk per query term per shard).
    pub pack_chunk_reads: usize,
    /// Pack byte RANGES read — one per query term per shard.
    pub pack_range_reads: usize,
    /// Bytes of pack chunk and pack range read.
    pub pack_bytes_read: u64,
    /// Why the search fell back from the posting pack. `None` when the pack answered, when the
    /// query is metadata-filtered (the pack does not serve that path), or when there was no shard.
    pub pack_fallback_reason: Option<&'static str>,
    /// Wall time spent resolving and scoring the query (the posting side), in microseconds.
    pub scoring_micros: u128,
    /// Wall time spent reconstructing the hits' metadata rows, in microseconds. Every path pays
    /// this; it is the cost that remains once the postings are addressed.
    pub metadata_micros: u128,
    /// Whether this search reconstructed the hits' metadata through the doc-id indexes.
    pub doc_index: bool,
    /// Doc-index chunks opened (one top chunk per shard, one bucket per hit).
    pub doc_index_chunk_reads: usize,
    /// Doc-index byte RANGES read (one per part of a hit's row).
    pub doc_index_range_reads: usize,
    /// Bytes of doc-index chunk and doc-index range read.
    pub doc_index_bytes_read: u64,
    /// Why the search scanned metadata instead of using the doc-id index. `None` when the
    /// index answered, or when there were no hits to reconstruct.
    pub doc_index_fallback_reason: Option<&'static str>,
}

pub fn search_sharded_lake_measured(
    lake: &Lorelake,
    collection_or_prefix: &str,
    query: &str,
    limit: usize,
    s3_client: Option<&crate::s3_loop::Client>,
    memory: &mut SearchMemoryStats,
) -> io::Result<Vec<ShardedSearchResult>> {
    search_sharded_lake_filtered_measured(
        lake,
        collection_or_prefix,
        query,
        limit,
        s3_client,
        memory,
        None,
    )
}
/// Metadata membership is applied before top-k, retaining at most 16 MiB of IDs per batch.
pub fn search_sharded_lake_filtered(
    lake: &Lorelake,
    collection: &str,
    query: &str,
    limit: usize,
    s3: Option<&crate::s3_loop::Client>,
    predicate: &dyn Fn(&DocMetadataRecord) -> bool,
) -> io::Result<Vec<ShardedSearchResult>> {
    search_sharded_lake_filtered_measured(
        lake,
        collection,
        query,
        limit,
        s3,
        &mut SearchMemoryStats::default(),
        Some(predicate),
    )
}
/// [`search_sharded_lake_filtered`] with the [`SearchMemoryStats`] face a caller needs to see
/// which path ran and what it read. The server's `/lake/search` uses this one so a scan fallback
/// is observable instead of silent.
pub fn search_sharded_lake_filtered_measured(
    lake: &Lorelake,
    collection_or_prefix: &str,
    query: &str,
    limit: usize,
    s3_client: Option<&crate::s3_loop::Client>,
    memory: &mut SearchMemoryStats,
    predicate: Option<&dyn Fn(&DocMetadataRecord) -> bool>,
) -> io::Result<Vec<ShardedSearchResult>> {
    let query_terms = lex_bm25_tokenize(query);
    if query_terms.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let term_refs: Vec<&str> = query_terms.iter().map(|s| s.as_str()).collect();

    // Locate matching shard refs
    let all_refs = lake.list_refs();
    let prefix = if collection_or_prefix.is_empty() {
        "crawl_shard"
    } else {
        collection_or_prefix
    };

    let matching_refs: Vec<String> = all_refs
        .into_iter()
        .filter(|r| r.starts_with(prefix) || r == collection_or_prefix)
        .collect();

    if matching_refs.is_empty() {
        return Ok(Vec::new());
    }

    // Keep only coordinates, never all segment buffers. Both BM25 passes hold
    // one batch's LXS3 at a time; metadata retains only the final top-k records.
    let mut segment_locations = Vec::new();
    let mut shard_versions: Vec<(String, String)> = Vec::new(); // (ref_name, version_hash)
    let mut version_zones: Vec<Vec<(u64, u64)>> = Vec::new(); // parallel to shard_versions: Lex doc-id zones
                                                              // (ref_name, head version, first index into `segment_locations`, segment count) — the span a
                                                              // term directory is bound to.
    let mut ref_spans: Vec<(String, String, usize, usize)> = Vec::new();

    for ref_name in &matching_refs {
        let Some(head) = lake.resolve_ref(ref_name) else {
            continue;
        };

        // Traverse the commit history of this shard ref to collect all segment batches
        let mut curr = Some(head.clone());
        let mut visited_versions = std::collections::HashSet::new();
        let span_start = segment_locations.len();

        while let Some(version_hash) = curr {
            if !visited_versions.insert(version_hash.clone()) {
                break;
            }
            let Some(version) = lake.get_version(&version_hash) else {
                break;
            };

            shard_versions.push((ref_name.clone(), version_hash.clone()));

            // Find IndexKind::Lex in TOC for this version
            for seg in &version.toc {
                if seg.kind == IndexKind::Lex {
                    segment_locations.push((seg.hash.clone(), version_hash.clone()));
                }
            }
            // The metadata of a document sits in the version that holds its segment, so a
            // version whose Lex zones are empty cannot hold a hit; remember the zones.
            version_zones.push(
                version
                    .toc
                    .iter()
                    .filter(|s| s.kind == IndexKind::Lex && s.zone.rows > 0)
                    .map(|s| (s.zone.min, s.zone.max))
                    .collect(),
            );

            // Walk to parent version (incremental multi-segment batch commit)
            curr = version.parents.first().cloned();
        }
        ref_spans.push((
            ref_name.clone(),
            head.clone(),
            span_start,
            segment_locations.len() - span_start,
        ));
    }

    let read_chunk = |hash: &str| -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if lake.read_chunk_into(hash, &mut bytes) {
            return Ok(bytes);
        }
        if let Some(client) = s3_client {
            return crate::s3_loop::fetch_chunk(client, hash);
        }
        Err(io::Error::other("missing or corrupt search chunk"))
    };
    let scoring_started = std::time::Instant::now();
    // The contiguous posting pack: an UNFILTERED query reads one byte range per term and never
    // opens a segment. A metadata-filtered query keeps the directory path (the pack carries no
    // metadata), so it never reports a pack fallback.
    let pack_hits = if predicate.is_none() {
        match pack_search(
            lake,
            s3_client,
            &ref_spans,
            &segment_locations,
            &term_refs,
            limit,
            memory,
        ) {
            Ok(Some(hits)) => {
                memory.pack = true;
                Some(hits)
            }
            Err(reason) => {
                memory.pack_fallback_reason = Some(reason);
                None
            }
            Ok(None) => None,
        }
    } else {
        None
    };
    let mut hits = Vec::new();
    if pack_hits.is_none() {
        let mut corpus_stats = crate::lex_bm25::Bm25CorpusStats::default();
        // The addressed path: when every shard ref carries a term directory bound to the head this
        // walk resolved, the query terms name the segments to read and the corpus statistics come
        // from the directory. Nothing else is opened.
        let mut has_term = match addressed_plan(
            lake,
            &read_chunk,
            &ref_spans,
            &segment_locations,
            &term_refs,
            memory,
        ) {
            Ok(Some((stats, candidates))) => {
                memory.addressed = true;
                corpus_stats = stats;
                candidates
            }
            // A fallback is correct but slow, and it must never be silent: the reason is surfaced
            // by the caller (server log line and /lake/search response field).
            Err(reason) => {
                memory.fallback_reason = Some(reason);
                Vec::new()
            }
            Ok(None) => Vec::new(), // no shard to search at all; nothing to accelerate
        };
        if !memory.addressed {
            // Pass 1 also records which segments carry a query term at all (a binary search in the term
            // directory). A segment without one cannot score a hit, so pass 2 does not read it again.
            has_term = Vec::with_capacity(segment_locations.len());
            for (hash, _) in &segment_locations {
                let bytes = read_chunk(hash)?;
                memory.peak_segment_bytes = memory.peak_segment_bytes.max(bytes.len());
                memory.segment_reads += 1;
                memory.segment_bytes_read += bytes.len() as u64;
                let segment = LexBm25Segment::open(&bytes)
                    .ok_or_else(|| io::Error::other("invalid LXS3 segment"))?;
                corpus_stats.observe(&segment, &term_refs);
                has_term.push(term_refs.iter().any(|t| segment.find(t).is_some()));
            }
        }
        if std::env::var("IOTADB_SEARCH_DEBUG").is_ok() {
            let (n, t) = corpus_stats.totals();
            let dfs = term_refs
                .iter()
                .map(|t| format!("{}={}", t, corpus_stats.df_of(t)))
                .collect::<Vec<_>>()
                .join(",");
            eprintln!("[search-debug] addressed={} pack={} pack_fallback={:?} n_docs={n} total_tokens={t} df={dfs}", memory.addressed, memory.pack, memory.pack_fallback_reason);
        }
        let mut allowed_for: Option<(String, Vec<u64>)> = None;
        for (seg_idx, (hash, version_hash)) in segment_locations.iter().enumerate() {
            if !has_term[seg_idx] {
                continue;
            }
            let mut allowed = Vec::new();
            if let Some(predicate) = predicate {
                if let Some((v, ids)) = &allowed_for {
                    if v == version_hash {
                        allowed = ids.clone();
                    }
                }
                if allowed_for.as_ref().is_none_or(|(v, _)| v != version_hash) {
                    let version = lake
                        .get_version(version_hash)
                        .ok_or_else(|| io::Error::other("missing filter metadata"))?;
                    let mut line = Vec::new();
                    let mut retain = |line: &[u8]| -> io::Result<()> {
                        for record in decode_metadata_tsv(line) {
                            if predicate(&record) {
                                if allowed.len() >= 2_000_000 {
                                    return Err(io::Error::other(
                                        "filter metadata batch exceeds two million IDs",
                                    ));
                                }
                                allowed.push(record.doc_id);
                            }
                        }
                        Ok(())
                    };
                    for h in &version.chunk_hashes {
                        let bytes = read_chunk(h)?;
                        memory.metadata_chunk_reads += 1;
                        for part in bytes.split_inclusive(|b| *b == b'\n') {
                            if line.len().saturating_add(part.len()) > 8 * 1024 * 1024 {
                                return Err(io::Error::other("metadata row exceeds 8 MiB"));
                            }
                            line.extend_from_slice(part);
                            if part.last() == Some(&b'\n') {
                                retain(&line)?;
                                line.clear();
                            }
                        }
                    }
                    retain(&line)?;
                    allowed.sort_unstable();
                    allowed_for = Some((version_hash.clone(), allowed.clone()));
                }
            }
            let bytes = read_chunk(hash)?;
            memory.segment_reads += 1;
            memory.segment_bytes_read += bytes.len() as u64;
            let segment = LexBm25Segment::open(&bytes)
                .ok_or_else(|| io::Error::other("invalid LXS3 segment"))?;
            if let crate::lex_bm25::SearchOutput::Hits(batch) = corpus_stats
                .search_segment_filtered(segment, &term_refs, limit, &|id| {
                    predicate.is_none() || allowed.binary_search(&id).is_ok()
                })
                .map_err(|e| io::Error::other(format!("BM25 search error: {e}")))?
            {
                hits.extend(batch);
                hits.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
                hits.truncate(limit);
            }
        }
    }
    if let Some(pack_hits) = pack_hits {
        hits = pack_hits;
    }
    memory.scoring_micros = scoring_started.elapsed().as_micros();
    let metadata_started = std::time::Instant::now();

    if hits.is_empty() {
        return Ok(Vec::new());
    }

    // Reconstruct metadata for hits: addressed by doc id when every shard's index can answer,
    // otherwise the full metadata walk (correct but slow, and never silent).
    let mut results = Vec::with_capacity(hits.len());
    let mut doc_metadata: std::collections::HashMap<u64, (DocMetadataRecord, String)> =
        match doc_index_lookup(lake, s3_client, &ref_spans, &shard_versions, &hits, memory) {
            Ok(map) => {
                memory.doc_index = true;
                map
            }
            Err(reason) => {
                memory.doc_index_fallback_reason = Some(reason);
                scan_hit_metadata(
                    lake,
                    &read_chunk,
                    &shard_versions,
                    &version_zones,
                    &hits,
                    memory,
                )?
            }
        };

    for (doc_id, score) in hits {
        let shard_idx = (doc_id >> 32) as usize;
        let fallback_shard = format!("{prefix}_{shard_idx}");

        let (rec, shard) = match doc_metadata.remove(&doc_id) {
            Some((r, s)) => (Some(r), s),
            None => (None, fallback_shard),
        };

        let canonical_url = rec
            .as_ref()
            .map(|m| m.canonical_url.clone())
            .unwrap_or_default();
        let title = rec.as_ref().map(|m| m.title.clone()).unwrap_or_default();
        let excerpt = rec.as_ref().map(|m| m.excerpt.clone()).unwrap_or_default();
        let content_sha256 = rec
            .as_ref()
            .map(|m| m.content_sha256.clone())
            .unwrap_or_default();
        let warc_record_id = rec
            .as_ref()
            .map(|m| m.warc_record_id.clone())
            .unwrap_or_default();
        let warc_date = rec
            .as_ref()
            .map(|m| m.warc_date.clone())
            .unwrap_or_default();

        results.push(ShardedSearchResult {
            doc_id,
            score,
            canonical_url,
            title,
            excerpt,
            content_sha256,
            warc_record_id,
            warc_date,
            shard,
        });
    }

    memory.metadata_micros = metadata_started.elapsed().as_micros();
    Ok(results)
}

// ─── The deterministic synthetic corpus ───────────────────────────────────────────

/// The deterministic synthetic corpus the lake benchmark harness generates (Orca item
/// 306's harness, `examples/lake_search_bench.rs`), as one implementation both the harness
/// and the validation fixture re-derive from.
///
/// Every document is a pure function of its ordinal and [`CorpusParams`]: a per-document
/// LCG stream, a Zipf-ish word sampler over a fixed vocabulary, marker terms at controlled
/// document frequencies, and a padded HTML body. No RNG dependency, no clock, no I/O.
pub mod synthetic {
    use super::RawRecord;
    use serde::{Deserialize, Serialize};

    /// The vocabulary size (distinct synthetic words).
    pub const VOCABULARY: usize = 24_000;
    /// The body padding target in bytes (the deployment's index-bytes-per-document shape).
    pub const PAD_BYTES: usize = 2_400;
    /// One unique host per this many documents (the deployment's domain spread).
    pub const HOST_DIVISOR: u64 = 17;
    /// `cyclone` is injected every this many documents.
    pub const CYCLONE_EVERY: u64 = 66;
    /// `climate` is injected every this many documents.
    pub const CLIMATE_EVERY: u64 = 12;
    /// `koala` is injected every this many documents ...
    pub const KOALA_EVERY: u64 = 1_999;
    /// ... but only below this document ordinal, so its document frequency is fixed.
    pub const KOALA_BELOW: u64 = 40_000;
    /// The fixed WARC date every synthetic document carries.
    pub const DATE: &str = "2026-12-07T00:00:00Z";

    /// The parameters that identify one synthetic corpus. The defaults are the harness's.
    #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
    pub struct CorpusParams {
        /// How many documents.
        pub docs: u64,
        /// The per-document seed is `seed_mix ^ (doc * seed_mul)`.
        pub seed_mix: u64,
        /// See [`CorpusParams::seed_mix`].
        pub seed_mul: u64,
        /// LCG multiplier.
        pub lcg_mul: u64,
        /// LCG increment.
        pub lcg_add: u64,
        /// LCG output shift.
        pub lcg_shift: u32,
    }

    impl Default for CorpusParams {
        fn default() -> Self {
            CorpusParams {
                docs: 250_000,
                seed_mix: 0x9E37_79B9_7F4A_7C15,
                seed_mul: 0xFF51_AFD7,
                lcg_mul: 6_364_136_223_846_793_005,
                lcg_add: 1_442_695_040_888_963_407,
                lcg_shift: 11,
            }
        }
    }

    /// Deterministic per-document state: a plain LCG, so a corpus is byte-identical across
    /// runs and boxes without pulling an rng dependency.
    #[derive(Clone, Debug)]
    pub struct Rng(u64);

    impl Rng {
        /// The stream for document `doc` under `params`.
        #[must_use]
        pub fn for_doc(doc: u64, params: &CorpusParams) -> Self {
            Rng(params.seed_mix ^ doc.wrapping_mul(params.seed_mul))
        }
        /// The next output word.
        pub fn next(&mut self, params: &CorpusParams) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(params.lcg_mul)
                .wrapping_add(params.lcg_add);
            self.0 >> params.lcg_shift
        }
        /// A value below `n`.
        pub fn below(&mut self, n: usize, params: &CorpusParams) -> usize {
            (self.next(params) % n as u64) as usize
        }
    }

    /// Vocabulary word `i`: the rank is scrambled so Zipf sampling spreads over the list.
    #[must_use]
    pub fn word(i: usize) -> String {
        format!("w{}", (i.wrapping_mul(2_654_435_761)) % VOCABULARY)
    }

    /// Zipf-ish: a word slot from a heavy head and a long tail, so document frequencies span
    /// several orders of magnitude the way a crawled corpus's do.
    pub fn zipf_word(rng: &mut Rng, params: &CorpusParams) -> String {
        let slot = if rng.next(params) % 100 < 40 {
            rng.below(200, params)
        } else if rng.next(params) % 100 < 60 {
            200 + rng.below(2_000, params)
        } else {
            2_200 + rng.below(21_800, params)
        };
        word(slot)
    }

    /// One synthetic document: an HTML shell, a Zipf-ish body, and the marker terms at their
    /// target rates. `doc` keys both the URL and the RNG stream, so the corpus is a pure
    /// function of the parameters.
    #[must_use]
    pub fn document(doc: u64, params: &CorpusParams) -> RawRecord {
        let mut rng = Rng::for_doc(doc, params);
        let mut body = String::with_capacity(PAD_BYTES + 200);
        let sentences = 12 + rng.below(10, params);
        for _ in 0..sentences {
            for _ in 0..(18 + rng.below(14, params)) {
                body.push_str(&zipf_word(&mut rng, params));
                body.push(' ');
            }
        }
        if doc.is_multiple_of(CYCLONE_EVERY) {
            body.push_str("cyclone cyclone warning ");
        }
        if doc.is_multiple_of(CLIMATE_EVERY) {
            body.push_str("climate climate policy ");
        }
        if doc.is_multiple_of(KOALA_EVERY) && doc < KOALA_BELOW {
            body.push_str("koala habitat survey ");
        }
        while body.len() < PAD_BYTES {
            body.push_str(&zipf_word(&mut rng, params));
            body.push(' ');
        }
        let host = doc / HOST_DIVISOR;
        RawRecord {
            url: format!("https://host{host}.example.au/docs/page-{doc}.html"),
            warc_record_id: format!("urn:uuid:bench-{doc}"),
            warc_date: DATE.to_string(),
            html_or_text: format!(
                "<html><head><title>bench page {doc}</title></head><body><p>{body}</p></body></html>"
            ),
            is_html: true,
            title: None,
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    /// The ingest path itself must not panic on a multibyte fallback title: the old
    /// code called `title.truncate(120)` on a byte index that could fall inside a
    /// multi-byte character. That panic is what crash-looped the Tier-1 `.au` ingest
    /// (204 panics in 6 h, every one at corpus_ingest.rs:494).
    #[test]
    fn extract_html_does_not_panic_on_a_multibyte_fallback_title() {
        let body = format!("{}\u{00e9} and more text", "a".repeat(119));
        let html = format!("<html><body><p>{}</p></body></html>", body);
        let doc = extract_html(
            &html,
            "https://example.au/story",
            "example.au",
            "warc-record-1",
            "2026-11-29",
        );
        assert!(doc.title.len() <= 120, "title is {} bytes", doc.title.len());
        assert!(doc.title.is_char_boundary(doc.title.len()));
    }

    /// A multibyte title and a multibyte excerpt must be cut on a character
    /// boundary, not panic (the panic is what crash-looped the Tier-1 ingest).
    #[test]
    fn truncation_never_splits_a_multibyte_character() {
        // 119 ASCII bytes, then a 2-byte 'e-acute' (bytes 119..121): byte 120 is
        // INSIDE that character, so a naive truncate(120) panics on it.
        let title = format!("{}\u{00e9}x", "a".repeat(119));
        assert!(
            !title.is_char_boundary(120),
            "the test input must straddle the boundary"
        );
        let cut = truncate_at_char_boundary(&title, 120);
        assert!(cut.len() <= 120, "cut is {} bytes", cut.len());
        assert!(
            title.is_char_boundary(cut.len()),
            "cut is not on a char boundary"
        );
        assert_eq!(cut, "a".repeat(119));

        // 499 ASCII bytes, then a 3-byte euro sign (bytes 499..502): byte 500 is
        // inside that character, so a byte-index slice at 500 panics.
        let body = format!("{}\u{20ac}", "b".repeat(499));
        assert!(body.len() > 500);
        let cut2 = truncate_at_char_boundary(&body, 500);
        assert!(cut2.len() <= 500, "cut is {} bytes", cut2.len());
        assert!(
            body.is_char_boundary(cut2.len()),
            "cut is not on a char boundary"
        );
        assert_eq!(cut2, "b".repeat(499));

        // ASCII input is unchanged, and a string already inside the limit is returned whole.
        assert_eq!(truncate_at_char_boundary("hello", 120), "hello");
        assert_eq!(
            truncate_at_char_boundary(&"x".repeat(120), 120),
            "x".repeat(120)
        );
    }

    use super::*;

    #[test]
    fn corpus_batches_bound_chunk_fsyncs_and_resume_preserves_old_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let config = IngestConfig {
            n_shards: 4,
            ..IngestConfig::default()
        };
        let records = |start: u64| {
            (start..start + 256).map(|i| {
                let mut seed = i + 1;
                let text = (0..80)
                    .map(|_| {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                        format!("word{seed:x} ")
                    })
                    .collect::<String>();
                RawRecord {
                    url: format!("https://host{i}.au/page"),
                    warc_record_id: format!("urn:{i}"),
                    warc_date: "2026-12-03".into(),
                    html_or_text: text,
                    is_html: false,
                    title: None,
                }
            })
        };
        let mut ingest = StreamingIngester::new(config.clone(), 64, None, None);
        for doc in records(0) {
            ingest.process_record(doc);
        }
        let corpus = ingest.finish();
        assert_eq!(corpus.stats.docs_indexed, 256);
        let first = corpus.seal_to(dir.path()).unwrap();
        // Regression control: the old 256-byte CDC policy writes hundreds of metadata files.
        assert!(
            first.chunks_written < 70,
            "{} per-chunk fsyncs",
            first.chunks_written
        );
        let old: Vec<_> = corpus
            .lake
            .chunks
            .chunks
            .iter()
            .map(|(h, b)| (h.clone(), b.clone()))
            .collect();
        let loaded = crate::load_from_dir(64, 256, 1024, dir.path())
            .unwrap()
            .unwrap();
        let mut ingest = StreamingIngester::new(config, 64, None, Some(loaded));
        for doc in records(256) {
            ingest.process_record(doc);
        }
        let resumed = ingest.finish();
        assert_eq!(resumed.stats.docs_indexed, 256);
        let next = resumed.seal_to(dir.path()).unwrap();
        assert!(next.chunks_written < 70);
        for (h, bytes) in old {
            assert_eq!(
                std::fs::read(crate::chunk_path(dir.path(), &h)).unwrap(),
                bytes
            );
        }
        let unchanged = resumed.seal_to(dir.path()).unwrap();
        assert_eq!(unchanged.chunks_written, 0);
        let loaded = crate::load_from_dir(64, 256, 1024, dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(loaded.list_refs(), resumed.lake.list_refs());
        for name in loaded.list_refs() {
            assert_eq!(loaded.resolve_ref(&name), resumed.lake.resolve_ref(&name));
        }
    }

    #[test]
    fn test_url_canonicalisation() {
        let (u1, h1) = canonicalize_url("HTTP://EXAMPLE.COM.AU:80/path//to/page.html?utm_source=twitter&b=2&ref=share&a=1#section").unwrap();
        assert_eq!(h1, "example.com.au");
        assert_eq!(u1, "http://example.com.au/path/to/page.html?a=1&b=2");

        let (u2, h2) =
            canonicalize_url("https://sydney.edu.au:443/research/?fbclid=1234&gclid=5678").unwrap();
        assert_eq!(h2, "sydney.edu.au");
        assert_eq!(u2, "https://sydney.edu.au/research/");
    }

    #[test]
    fn test_simhash_near_duplicates() {
        let text1 = "Australia climate research initiative announces sovereign high performance computing cloud storage system for meteorological and oceanographic observations across the Southern Ocean and Antarctica to monitor carbon cycles and global warming patterns in marine ecosystems with high precision satellite telemetry and autonomous underwater gliders deployed by national research vessels across the southern continent and territorial waters.";
        let text2 = "Australia climate research initiative announces sovereign high performance computing cloud storage system for meteorological and oceanographic observations across the Southern Ocean and Antarctica to monitor carbon cycles and global warming patterns in marine ecosystems with high precision satellite telemetry and autonomous underwater gliders deployed by national research vessels across the southern continent and territorial waters updated.";
        let text3 = "Quantum computing algorithms for portfolio optimization in financial markets using superconducting transmon qubits and quantum approximate optimization algorithms to minimize risk and maximize returns across diverse asset classes in global equity trading.";

        let h1 = compute_simhash(text1);
        let h2 = compute_simhash(text2);
        let h3 = compute_simhash(text3);

        let d12 = simhash_hamming(h1, h2);
        let d13 = simhash_hamming(h1, h3);

        assert!(
            d12 <= 3,
            "Near duplicates must have Hamming distance <= 3, got {d12}"
        );
        assert!(
            d13 > 10,
            "Completely different text must have large Hamming distance, got {d13}"
        );

        let mut filter = SimHashFilter::new();
        assert!(filter
            .check_or_insert(h1, "https://example.com.au/doc1")
            .is_none());
        assert_eq!(
            filter.check_or_insert(h2, "https://example.com.au/doc2"),
            Some("https://example.com.au/doc1".to_string())
        );
        assert!(filter
            .check_or_insert(h3, "https://example.com.au/doc3")
            .is_none());
    }

    #[test]
    fn test_zero_raw_html_persistence() {
        let raw_html = r#"
            <!DOCTYPE html>
            <html>
            <head>
                <title>CSIRO Climate Science &amp; Oceans</title>
                <script>alert("tracker"); console.log("eval");</script>
                <style>body { background: #000; }</style>
            </head>
            <body>
                <!-- navigation comment -->
                <nav><a href="/home">Home</a></nav>
                <h1>Australian Oceanic Observations</h1>
                <p>The Southern Ocean plays a vital role in global heat distribution &amp; carbon cycles.</p>
                <div class="footer"><p>Copyright 2026 CSIRO Australia.</p></div>
            </body>
            </html>
        "#;

        let doc = extract_html(
            raw_html,
            "https://csiro.au/climate",
            "csiro.au",
            "urn:uuid:1111-2222-3333",
            "2026-11-28T01:00:00Z",
        );

        assert_eq!(doc.title, "CSIRO Climate Science & Oceans");
        assert!(!doc.clean_text.contains("<script"));
        assert!(!doc.clean_text.contains("alert"));
        assert!(!doc.clean_text.contains("<style"));
        assert!(!doc.clean_text.contains("<!--"));
        assert!(!doc.clean_text.contains("<p>"));
        assert!(!doc.clean_text.contains("<div>"));
        assert!(doc.clean_text.contains("# Australian Oceanic Observations"));
        assert!(doc.clean_text.contains(
            "The Southern Ocean plays a vital role in global heat distribution & carbon cycles."
        ));
        assert_eq!(doc.content_sha256.len(), 64);
    }

    #[test]
    fn filtered_search_applies_membership_before_top_one() {
        let records = vec![
            RawRecord {
                url: "https://first.com.au/a".into(),
                warc_record_id: "first".into(),
                warc_date: String::new(),
                html_or_text: "climate climate climate research".into(),
                is_html: false,
                title: Some("Climate".into()),
            },
            RawRecord {
                url: "https://second.gov.au/b".into(),
                warc_record_id: "second".into(),
                warc_date: String::new(),
                html_or_text: "climate weather ocean forecast science research temperature".into(),
                is_html: false,
                title: Some("Weather".into()),
            },
        ];
        let corpus = ingest_records(
            records,
            &IngestConfig {
                tld: Some(".au".into()),
                host_allowlist: None,
                n_shards: 1,
                shard_prefix: "crawl_shard".into(),
            },
        );
        let first = search_sharded_lake(&corpus.lake, "crawl_shard", "climate", 1, None).unwrap();
        assert_eq!(first.len(), 1);
        let filtered =
            search_sharded_lake_filtered(&corpus.lake, "crawl_shard", "climate", 1, None, &|r| {
                r.canonical_url != first[0].canonical_url
            })
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_ne!(filtered[0].canonical_url, first[0].canonical_url);
    }
    #[test]
    fn test_tsv_metadata_serialization_round_trip() {
        let records = vec![
            DocMetadataRecord {
                doc_id: 1,
                canonical_url: "https://anu.edu.au/research".to_string(),
                content_sha256: "abcdef1234567890abcdef1234567890abcdef1234567890abcdef1234567890"
                    .to_string(),
                warc_record_id: "urn:uuid:abc-123".to_string(),
                warc_date: "2026-11-28T02:00:00Z".to_string(),
                title: "Research\tANU\nAustralian National University".to_string(),
                excerpt: "ANU leads world-class research in astronomical and space sciences."
                    .to_string(),
            },
            DocMetadataRecord {
                doc_id: 2,
                canonical_url: "https://unimelb.edu.au/science".to_string(),
                content_sha256: "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"
                    .to_string(),
                warc_record_id: "urn:uuid:def-456".to_string(),
                warc_date: "2026-11-28T02:30:00Z".to_string(),
                title: "Melbourne Science".to_string(),
                excerpt: "Faculty of Science at Melbourne.".to_string(),
            },
        ];

        let bytes = encode_metadata_tsv(&records);
        let decoded = decode_metadata_tsv(&bytes);
        assert_eq!(decoded, records);

        let r1 = find_metadata_record_in_tsv(&bytes, 1).unwrap();
        assert_eq!(r1, records[0]);

        let r2 = find_metadata_record_in_tsv(&bytes, 2).unwrap();
        assert_eq!(r2, records[1]);

        assert!(find_metadata_record_in_tsv(&bytes, 999).is_none());
    }

    #[test]
    fn test_sharded_ingest_and_bm25_search() {
        let docs = vec![
            RawRecord {
                url: "https://bom.gov.au/climate/warning".to_string(),
                warc_record_id: "urn:uuid:warc-bom-1".to_string(),
                warc_date: "2026-11-28T03:00:00Z".to_string(),
                html_or_text: "<html><head><title>BOM Weather Warning</title></head><body><h1>Severe Tropical Cyclone Warning</h1><p>Category 4 tropical cyclone approaching the Queensland coast.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
            RawRecord {
                url: "https://csiro.au/oceans/research".to_string(),
                warc_record_id: "urn:uuid:warc-csiro-2".to_string(),
                warc_date: "2026-11-28T03:05:00Z".to_string(),
                html_or_text: "<html><head><title>CSIRO Marine Observations</title></head><body><h1>Ocean Temperature Sensors</h1><p>Coral reef biodiversity monitoring in tropical Queensland waters.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
            RawRecord {
                url: "https://unsw.edu.au/quantum/computing".to_string(),
                warc_record_id: "urn:uuid:warc-unsw-3".to_string(),
                warc_date: "2026-11-28T03:10:00Z".to_string(),
                html_or_text: "<html><head><title>UNSW Quantum Lab</title></head><body><h1>Silicon Spin Qubits</h1><p>Scalable error correction architectures for silicon quantum processors.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
        ];

        let config = IngestConfig {
            tld: Some(".au".to_string()),
            host_allowlist: None,
            n_shards: 2,
            shard_prefix: "crawl_shard".to_string(),
        };

        let corpus = ingest_records(docs, &config);
        assert_eq!(corpus.stats.docs_indexed, 3);
        assert!(corpus.stats.raw_html_bytes_dropped > 0);

        // Search for "cyclone"
        let hits = search_sharded_lake(&corpus.lake, "crawl_shard", "cyclone", 10, None).unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].canonical_url, "https://bom.gov.au/climate/warning");
        assert!(hits[0].title.contains("BOM Weather Warning"));
        assert!(hits[0].score > 0.0);

        // Search for "quantum"
        let q_hits = search_sharded_lake(&corpus.lake, "crawl_shard", "quantum", 10, None).unwrap();
        assert!(!q_hits.is_empty());
        assert_eq!(
            q_hits[0].canonical_url,
            "https://unsw.edu.au/quantum/computing"
        );
    }

    fn fixture_docs() -> Vec<RawRecord> {
        let docs = vec![
            RawRecord {
                url: "https://bom.gov.au/climate/warning".to_string(),
                warc_record_id: "urn:uuid:warc-bom-1".to_string(),
                warc_date: "2026-11-28T03:00:00Z".to_string(),
                html_or_text: "<html><head><title>BOM Weather Warning</title></head><body><h1>Severe Tropical Cyclone Warning</h1><p>Category 4 tropical cyclone approaching the Queensland coast.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
            RawRecord {
                url: "https://csiro.au/oceans/research".to_string(),
                warc_record_id: "urn:uuid:warc-csiro-2".to_string(),
                warc_date: "2026-11-28T03:05:00Z".to_string(),
                html_or_text: "<html><head><title>CSIRO Marine Observations</title></head><body><h1>Ocean Temperature Sensors</h1><p>Coral reef biodiversity monitoring in tropical Queensland waters.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
            RawRecord {
                url: "https://unsw.edu.au/quantum/computing".to_string(),
                warc_record_id: "urn:uuid:warc-unsw-3".to_string(),
                warc_date: "2026-11-28T03:10:00Z".to_string(),
                html_or_text: "<html><head><title>UNSW Quantum Lab</title></head><body><h1>Silicon Spin Qubits</h1><p>Scalable error correction architectures for silicon quantum processors, after the cyclone season.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
        ];
        docs
    }

    fn directory_fixture() -> ShardedCorpus {
        let config = IngestConfig {
            tld: Some(".au".to_string()),
            host_allowlist: None,
            n_shards: 2,
            shard_prefix: "crawl_shard".to_string(),
        };
        ingest_records(fixture_docs(), &config)
    }

    /// The addressed path must return what the scan returns — same hits, same scores — while
    /// reading only the segments the query terms name. This is the property the change exists for.
    #[test]
    fn directory_search_matches_the_scan() {
        let mut corpus = directory_fixture();

        let mut scan = SearchMemoryStats::default();
        let scanned = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut scan,
        )
        .unwrap();
        assert!(!scanned.is_empty());
        assert!(!scan.addressed);
        assert_eq!(
            scan.fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_NO_DIRECTORY)
        );

        for shard in &corpus.shard_refs {
            build_shard_term_directory(&mut corpus.lake, shard).expect("directory");
        }

        let mut addressed = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut addressed,
        )
        .unwrap();
        assert!(addressed.addressed, "the directory must be used");
        assert_eq!(
            hits, scanned,
            "the addressed path must answer exactly what the scan answers"
        );
        assert!(addressed.segment_bytes_read < scan.segment_bytes_read);
        assert!(addressed.directory_chunk_reads > 0);

        // A term no document contains costs no segment read at all on the addressed path.
        let mut absent = SearchMemoryStats::default();
        let none = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "zzzznotaword",
            10,
            None,
            &mut absent,
        )
        .unwrap();
        assert!(none.is_empty());
        assert!(absent.addressed);
        assert_eq!(absent.segment_reads, 0);
    }

    /// The pack path must return what the scan returns — same hits, same scores, same order —
    /// while reading NO segment at all. This is the property the change exists for.
    #[test]
    fn pack_search_matches_the_scan() {
        let mut corpus = directory_fixture();
        let tmp = tempfile::tempdir().unwrap();

        let mut scan = SearchMemoryStats::default();
        // `cyclone cyclone` is the M-A case: the scan's union fold scores a duplicated term
        // twice (df once), and the pack must do exactly the same. It went red before the fix
        // because the pack de-duplicated the term and the scan did not (scan scores were
        // exactly 2.000000x the pack's).
        let queries = [
            "cyclone",
            "tropical cyclone",
            "quantum",
            "zzzznotaword",
            "cyclone cyclone",
        ];
        let expected: Vec<Vec<ShardedSearchResult>> = queries
            .iter()
            .map(|q| {
                search_sharded_lake_measured(&corpus.lake, "crawl_shard", q, 10, None, &mut scan)
                    .unwrap()
            })
            .collect();
        assert!(!expected[0].is_empty());
        assert!(!scan.pack);

        for shard in &corpus.shard_refs {
            build_shard_posting_pack(&mut corpus.lake, shard, tmp.path()).expect("pack");
        }

        for (query, want) in queries.iter().zip(expected.iter()) {
            let mut packed = SearchMemoryStats::default();
            let hits = search_sharded_lake_measured(
                &corpus.lake,
                "crawl_shard",
                query,
                10,
                None,
                &mut packed,
            )
            .unwrap();
            assert!(packed.pack, "query `{query}`: the pack must be used");
            assert_eq!(
                packed.segment_reads, 0,
                "query `{query}`: the pack path must open no segment"
            );
            assert_eq!(
                &hits, want,
                "query `{query}`: the pack must answer exactly what the walk answers"
            );
        }

        // An absent term costs one bucket read per shard and no range read at all.
        let mut absent = SearchMemoryStats::default();
        let none = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "zzzznotaword",
            10,
            None,
            &mut absent,
        )
        .unwrap();
        assert!(none.is_empty());
        assert!(absent.pack);
        assert_eq!(absent.pack_range_reads, 0);
    }

    /// The negative control: a pack built for an older head must NOT be used once the shard has
    /// moved on, and the answer must still be the walk's answer.
    #[test]
    fn a_stale_pack_is_not_used() {
        let mut corpus = directory_fixture();
        let tmp = tempfile::tempdir().unwrap();
        for shard in &corpus.shard_refs {
            build_shard_posting_pack(&mut corpus.lake, shard, tmp.path()).expect("pack");
        }
        let extra = RawRecord {
            url: "https://bom.gov.au/climate/cyclone".to_string(),
            warc_record_id: "urn:uuid:warc-bom-9".to_string(),
            warc_date: "2026-11-28T04:00:00Z".to_string(),
            html_or_text: "<html><head><title>Cyclone Bulletin</title></head><body><p>Another tropical cyclone update for the coast.</p></body></html>".to_string(),
            is_html: true,
            title: None,
        };
        let mut ingester = StreamingIngester::new(
            IngestConfig {
                tld: Some(".au".to_string()),
                host_allowlist: None,
                n_shards: 2,
                shard_prefix: "crawl_shard".to_string(),
            },
            25_000,
            None,
            Some(corpus.lake.clone()),
        );
        ingester.process_record(extra);
        let next = ingester.finish();
        corpus.lake = next.lake;

        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert!(!hits.is_empty());
        assert!(!memory.pack, "a stale pack must fall back");
        assert_eq!(
            memory.pack_fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_PACK_STALE_HEAD)
        );
    }

    /// A pack on ONE shard of two is never used: a partial answer would miss hits.
    #[test]
    fn a_partial_pack_is_not_used() {
        let mut corpus = directory_fixture();
        let tmp = tempfile::tempdir().unwrap();
        build_shard_posting_pack(&mut corpus.lake, &corpus.shard_refs[0], tmp.path())
            .expect("pack");
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert!(!hits.is_empty());
        assert!(!memory.pack);
        assert_eq!(
            memory.pack_fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_PACK_PARTIAL)
        );
    }

    /// Commit a pack version whose bucket for `term` was rewritten by `tamper`: the top chunk's
    /// declared bucket hash names the tampered bytes, so the directory is self-consistent and
    /// only reader-side structural validation can refuse it.
    fn commit_tampered_pack_bucket(
        lake: &mut Lorelake,
        shard_ref: &str,
        term: &str,
        tamper: impl Fn(&mut crate::posting_pack::PackBucket),
    ) {
        let blake3_hex = |bytes: &[u8]| -> String {
            wirefold::crypto::blake3(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };
        let pack_ref = crate::corpus_ingest::post_pack_ref(shard_ref);
        let head = lake.resolve_ref(&pack_ref).expect("pack ref");
        let version = lake.get_version(&head).expect("pack version").clone();
        let segs: Vec<&crate::IndexSegment> = version
            .toc
            .iter()
            .filter(|s| s.kind == IndexKind::PostPack)
            .collect();
        let mut top_bytes = Vec::new();
        assert!(lake.read_chunk_into(&segs[0].hash, &mut top_bytes));
        let mut directory =
            crate::posting_pack::PackDirectory::from_bytes(&top_bytes).expect("top");
        let ordinal = directory.bucket_of(&crate::posting_pack::pack_key(term));
        let position = 1 + ordinal;
        let mut bucket_bytes = Vec::new();
        assert!(lake.read_chunk_into(&segs[position].hash, &mut bucket_bytes));
        let mut bucket =
            crate::posting_pack::PackBucket::from_bytes(&bucket_bytes).expect("bucket");
        tamper(&mut bucket);
        let tampered = bucket.to_bytes();
        directory.buckets[ordinal] = blake3_hex(&tampered);
        let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(segs.len());
        for (i, seg) in segs.iter().enumerate() {
            buffers.push(if i == 0 {
                directory.to_bytes()
            } else if i == position {
                tampered.clone()
            } else {
                let mut b = Vec::new();
                assert!(lake.read_chunk_into(&seg.hash, &mut b));
                b
            });
        }
        let inputs: Vec<crate::IndexInput<'_>> = buffers
            .iter()
            .map(|bytes| crate::IndexInput {
                kind: IndexKind::PostPack,
                bytes: bytes.as_slice(),
                zone: crate::partition::PartitionStats {
                    min: 0,
                    max: 0,
                    rows: 0,
                },
            })
            .collect();
        lake.commit_indexed(&pack_ref, b"", &inputs);
    }

    /// M-C: a hash-consistent but UNSORTED pack bucket must be refused as damage and fall back
    /// to the walk. A binary search over it can miss a present term, and a miss that counts as
    /// absence returns a NARROWER result set while reporting a clean pack path.
    #[test]
    fn an_unsorted_pack_bucket_falls_back_instead_of_narrowing() {
        let mut corpus = directory_fixture();
        let tmp = tempfile::tempdir().unwrap();
        let baseline = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut SearchMemoryStats::default(),
        )
        .unwrap();
        assert!(!baseline.is_empty());
        for shard in &corpus.shard_refs {
            build_shard_posting_pack(&mut corpus.lake, shard, tmp.path()).expect("pack");
        }
        commit_tampered_pack_bucket(
            &mut corpus.lake,
            &corpus.shard_refs[0],
            "cyclone",
            |bucket| {
                if bucket.entries.len() >= 2 {
                    bucket.entries.swap(0, 1);
                } else {
                    // Equal keys are refused too, so a one-term bucket still exercises the check.
                    let first = bucket.entries[0];
                    bucket.entries.push(first);
                }
            },
        );
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(
            hits, baseline,
            "the tampered bucket must not narrow the result set"
        );
        assert!(!memory.pack, "an unsorted bucket must not be trusted");
        assert_eq!(
            memory.pack_fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_PACK_DAMAGED)
        );
    }

    /// M-D: a pre-pack reader drops the unknown `p` TOC entries, so its recomputed version hash
    /// no longer equals the hash in `refs`/`manifests` and it REFUSES the whole lake. That is why
    /// rollback is not a binary swap alone: the manifests file is snapshotted before the build
    /// and restored with `refs`. This test encodes the failure so the procedure cannot regress.
    #[test]
    fn a_pack_version_is_not_readable_by_a_pre_pack_reader() {
        let mut corpus = directory_fixture();
        let tmp = tempfile::tempdir().unwrap();
        for shard in &corpus.shard_refs {
            build_shard_posting_pack(&mut corpus.lake, shard, tmp.path()).expect("pack");
        }
        for shard in &corpus.shard_refs {
            let head = corpus
                .lake
                .resolve_ref(&crate::corpus_ingest::post_pack_ref(shard))
                .expect("pack ref");
            let version = corpus.lake.get_version(&head).expect("version").clone();
            assert_eq!(
                version.content_hash(),
                head,
                "the new reader validates the pack version"
            );
            let mut old_reader = version.clone();
            old_reader.toc.retain(|s| s.kind != IndexKind::PostPack);
            assert_ne!(
                old_reader.content_hash(),
                head,
                "a pre-pack reader must disagree: that mismatch is the 'manifest hash mismatch' it refuses on"
            );
        }
    }

    /// Regression test: when a current `TermDirectory` exists for the shard head,
    /// `commit_shard_posting_pack` must reuse `term_dir.bucket_count` directly instead of
    /// sizing from the sum of per-segment term counts (which over-counts repeated terms).
    #[test]
    fn commit_shard_posting_pack_uses_term_directory_bucket_count_directly() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let shard = "crawl_shard_0";
        let vocab: String = (0..300)
            .map(|i| format!("repterm{i:03}"))
            .collect::<Vec<_>>()
            .join(" ");
        for seg_idx in 0..250u64 {
            let index =
                crate::lex_bm25::Bm25Index::build(std::iter::once((seg_idx, vocab.as_str())));
            let seg_bytes = index.segment_bytes();
            let input = crate::IndexInput {
                kind: IndexKind::Lex,
                bytes: &seg_bytes,
                zone: crate::partition::PartitionStats {
                    min: seg_idx,
                    max: seg_idx,
                    rows: 1,
                },
            };
            lake.commit_indexed(shard, b"", &[input]);
        }

        let term_dir = build_shard_term_directory(&mut lake, shard).expect("term directory");
        let sum_of_segment_terms: u64 = term_dir.segments.iter().map(|s| s.terms).sum();
        assert_eq!(sum_of_segment_terms, 250 * 300);
        assert_eq!(term_dir.bucket_count, 16);
        assert_ne!(
            pack_bucket_count(sum_of_segment_terms),
            term_dir.bucket_count,
            "fixture must separate TermDirectory.bucket_count (16) from pack_bucket_count(sum_of_segment_terms) (32)"
        );

        let tmp = tempfile::tempdir().unwrap();
        let built = build_shard_posting_pack(&mut lake, shard, tmp.path()).expect("posting pack");
        let parsed_top = crate::posting_pack::PackDirectory::from_bytes(&built.top)
            .expect("valid pack top chunk");
        assert_eq!(
            built.directory.bucket_count, term_dir.bucket_count,
            "posting pack must reuse TermDirectory.bucket_count"
        );
        assert_eq!(
            parsed_top.bucket_count, term_dir.bucket_count,
            "serialized pack top chunk must carry TermDirectory.bucket_count"
        );
        assert_ne!(
            parsed_top.bucket_count,
            pack_bucket_count(sum_of_segment_terms),
            "assertion fails if sum(s.terms) is used instead of TermDirectory.bucket_count"
        );
    }

    /// When no `TermDirectory` exists or when its head is stale, `commit_shard_posting_pack`
    /// must fall back to `pack_bucket_count(estimated_terms)` rather than trusting stale sizing.
    #[test]
    fn commit_shard_posting_pack_falls_back_when_term_directory_absent_or_stale() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let shard = "crawl_shard_0";
        let vocab: String = (0..70_000)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let seg0 = crate::lex_bm25::Bm25Index::build(std::iter::once((0u64, vocab.as_str())))
            .segment_bytes();
        let input0 = crate::IndexInput {
            kind: IndexKind::Lex,
            bytes: &seg0,
            zone: crate::partition::PartitionStats {
                min: 0,
                max: 0,
                rows: 1,
            },
        };
        lake.commit_indexed(shard, b"", &[input0]);

        // (a) No TermDirectory exists: fallback sizing from raw segment bytes applies.
        let expected_fallback_absent = pack_bucket_count((seg0.len() as u64 / 64).max(1));
        assert_eq!(expected_fallback_absent, 16);
        let tmp_absent = tempfile::tempdir().unwrap();
        let built_absent =
            build_shard_posting_pack(&mut lake, shard, tmp_absent.path()).expect("pack absent");
        assert_eq!(
            built_absent.directory.bucket_count, expected_fallback_absent,
            "absent TermDirectory must use fallback bucket sizing"
        );

        // Build a current TermDirectory at head 0 (70,000 distinct terms -> 32 buckets).
        let term_dir = build_shard_term_directory(&mut lake, shard).expect("term directory");
        assert_eq!(term_dir.bucket_count, 32);
        let tmp_current = tempfile::tempdir().unwrap();
        let built_current =
            build_shard_posting_pack(&mut lake, shard, tmp_current.path()).expect("pack current");
        assert_eq!(
            built_current.directory.bucket_count, 32,
            "current TermDirectory must supply bucket_count=32"
        );

        // (b) Advance the shard head so the TermDirectory is stale: must fall back (16 != 32).
        let seg1 = crate::lex_bm25::Bm25Index::build(std::iter::once((1u64, "coastal update")))
            .segment_bytes();
        let input1 = crate::IndexInput {
            kind: IndexKind::Lex,
            bytes: &seg1,
            zone: crate::partition::PartitionStats {
                min: 1,
                max: 1,
                rows: 1,
            },
        };
        lake.commit_indexed(shard, b"", &[input1]);

        let expected_fallback_stale =
            pack_bucket_count(((seg0.len() as u64 / 64) + (seg1.len() as u64 / 64)).max(1));
        assert_eq!(expected_fallback_stale, 16);
        assert_ne!(
            expected_fallback_stale, term_dir.bucket_count,
            "fixture must separate stale TermDirectory.bucket_count (32) from fallback (16)"
        );
        let tmp_stale = tempfile::tempdir().unwrap();
        let built_stale =
            build_shard_posting_pack(&mut lake, shard, tmp_stale.path()).expect("pack stale");
        let parsed_stale =
            crate::posting_pack::PackDirectory::from_bytes(&built_stale.top).expect("top");
        assert_eq!(
            built_stale.directory.bucket_count, expected_fallback_stale,
            "stale TermDirectory must fall back to pack_bucket_count"
        );
        assert_eq!(parsed_stale.bucket_count, expected_fallback_stale);
    }

    /// The doc-id index must return exactly the scan's answer for every metadata field, at
    /// every limit, for a common, a rare and an absent term, while opening only the hit rows.
    #[test]
    fn doc_index_search_matches_the_scan() {
        let mut corpus = directory_fixture();
        let queries = [
            "cyclone",
            "quantum",
            "tropical cyclone",
            "cyclone cyclone",
            "zzzznotaword",
        ];
        let limits = [1usize, 3, 10, 50];
        let mut expected = Vec::new();
        let mut scan_metadata_reads = 0usize;
        for query in queries {
            for limit in limits {
                let mut memory = SearchMemoryStats::default();
                let hits = search_sharded_lake_measured(
                    &corpus.lake,
                    "crawl_shard",
                    query,
                    limit,
                    None,
                    &mut memory,
                )
                .unwrap();
                scan_metadata_reads += memory.metadata_chunk_reads;
                expected.push((query, limit, hits));
            }
        }
        assert!(expected.iter().any(|(_, _, hits)| !hits.is_empty()));
        for shard in &corpus.shard_refs {
            build_shard_doc_index(&mut corpus.lake, shard).expect("doc index");
        }
        let mut indexed_metadata_reads = 0usize;
        for (query, limit, want) in expected {
            let mut memory = SearchMemoryStats::default();
            let hits = search_sharded_lake_measured(
                &corpus.lake,
                "crawl_shard",
                query,
                limit,
                None,
                &mut memory,
            )
            .unwrap();
            indexed_metadata_reads += memory.metadata_chunk_reads;
            assert_eq!(
                hits, want,
                "query `{query}`, limit {limit}: every field must match the scan"
            );
            if want.is_empty() {
                continue;
            }
            assert!(memory.doc_index, "query `{query}`: the index must answer");
            assert_eq!(memory.doc_index_fallback_reason, None);
            assert!(memory.doc_index_chunk_reads >= 1);
            assert!(
                memory.doc_index_range_reads >= want.len(),
                "one bounded read per hit row"
            );
        }
        assert_eq!(
            indexed_metadata_reads, 0,
            "the indexed path opens no metadata chunk at all"
        );
        assert!(scan_metadata_reads > 0);
    }

    /// The deployed lake's older chunks were written with a small CDC target, so one metadata
    /// row can span many chunks. A fixed two-part address silently dropped those rows, and one
    /// dropped hit made the whole request fall back to the scan. This is that shape in
    /// miniature: with 16/32/64-byte chunks every row spans more than two, and the index must
    /// still answer.
    #[test]
    fn a_row_spanning_more_than_two_chunks_is_still_indexed() {
        let config = IngestConfig {
            tld: Some(".au".to_string()),
            host_allowlist: None,
            n_shards: 2,
            shard_prefix: "crawl_shard".to_string(),
        };
        let mut ingester = StreamingIngester::new(config, 25_000, None, None);
        // Small enough that a ~1 KiB metadata row crosses several chunk boundaries.
        ingester.lake.chunk_size = (16, 32, 64);
        for rec in fixture_docs() {
            assert!(ingester.process_record(rec));
        }
        let mut corpus = ingester.finish();

        let mut scan = SearchMemoryStats::default();
        let baseline = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut scan,
        )
        .unwrap();
        assert!(!baseline.is_empty());

        let mut entries = 0u64;
        for shard in &corpus.shard_refs {
            entries += build_shard_doc_index(&mut corpus.lake, shard)
                .expect("doc index")
                .entries;
        }
        assert_eq!(entries, 3, "every metadata row must be addressable");

        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(hits, baseline, "the index must not change the answer");
        assert!(
            memory.doc_index,
            "fallback: {:?}",
            memory.doc_index_fallback_reason
        );
        assert_eq!(memory.doc_index_fallback_reason, None);
    }

    /// A search must read only the doc-index bytes it addresses. The top chunk carries one
    /// metadata-chunk hash per chunk in the shard's history (about a million per shard, ~30 MB,
    /// on the deployed lake); reading or parsing all of it per query is a fixed multi-second
    /// cost that does not depend on the term. This fixture has small chunks, so its top is much
    /// larger than the handful of hashes one query needs: on de21b17d the whole top was read and
    /// the bound below is red.
    #[test]
    fn a_query_reads_only_the_doc_index_bytes_it_addresses() {
        let config = IngestConfig {
            tld: Some(".au".to_string()),
            host_allowlist: None,
            n_shards: 2,
            shard_prefix: "crawl_shard".to_string(),
        };
        let mut ingester = StreamingIngester::new(config, 25_000, None, None);
        ingester.lake.chunk_size = (16, 32, 64);
        let base = fixture_docs();
        for i in 0..800 {
            let mut rec = base[i % base.len()].clone();
            rec.url = format!("https://example{}.au/page/{i}", i % 5);
            rec.warc_record_id = format!("urn:uuid:warc-{i}");
            rec.html_or_text = format!(
                "{}\n<p>unique filler {i} {}</p>",
                rec.html_or_text,
                "lorem ipsum dolor sit amet ".repeat(i % 7)
            );
            assert!(ingester.process_record(rec));
        }
        let mut corpus = ingester.finish();
        let mut top_bytes = 0usize;
        for shard in &corpus.shard_refs {
            let built = build_shard_doc_index(&mut corpus.lake, shard).expect("doc index");
            top_bytes += built.to_bytes().len();
        }
        assert!(
            top_bytes > 64 * 1024,
            "the fixture must have a top worth avoiding: {top_bytes} bytes"
        );
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert!(!hits.is_empty());
        assert!(
            memory.doc_index,
            "fallback: {:?}",
            memory.doc_index_fallback_reason
        );
        assert!(
            memory.doc_index_bytes_read < top_bytes as u64,
            "a query read {} doc-index bytes for a {top_bytes}-byte top table",
            memory.doc_index_bytes_read
        );
    }

    /// A shard whose index has gone stale after a new commit is refused, and the search still
    /// answers exactly what the scan answers.
    #[test]
    fn a_stale_doc_index_falls_back_to_the_scan() {
        let mut corpus = directory_fixture();
        let baseline = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut SearchMemoryStats::default(),
        )
        .unwrap();
        for shard in &corpus.shard_refs {
            build_shard_doc_index(&mut corpus.lake, shard).expect("doc index");
        }
        corpus
            .lake
            .commit(&corpus.shard_refs[0], b"a later empty version");
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(hits, baseline);
        assert!(!memory.doc_index);
        assert_eq!(
            memory.doc_index_fallback_reason,
            Some(FALLBACK_DOC_STALE_HEAD)
        );
    }

    /// One shard with an index and one without is a PARTIAL index, and partial is never used.
    #[test]
    fn a_partial_doc_index_falls_back_to_the_scan() {
        let mut corpus = directory_fixture();
        let baseline = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut SearchMemoryStats::default(),
        )
        .unwrap();
        build_shard_doc_index(&mut corpus.lake, &corpus.shard_refs[0]).expect("doc index");
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(hits, baseline);
        assert!(!memory.doc_index);
        assert_eq!(memory.doc_index_fallback_reason, Some(FALLBACK_DOC_PARTIAL));
    }

    /// A hash-consistent but wrongly-declared bucket is damage, not an answer: the reader must
    /// refuse it and scan, never report a narrower result as an indexed success.
    #[test]
    fn a_damaged_doc_index_falls_back_instead_of_narrowing() {
        let mut corpus = directory_fixture();
        let baseline = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut SearchMemoryStats::default(),
        )
        .unwrap();
        for shard in &corpus.shard_refs {
            build_shard_doc_index(&mut corpus.lake, shard).expect("doc index");
        }
        let shard = corpus.shard_refs[0].clone();
        let index_ref = doc_index_ref(&shard);
        let head = corpus.lake.resolve_ref(&index_ref).expect("index ref");
        let version = corpus.lake.get_version(&head).expect("version").clone();
        let top = version
            .toc
            .iter()
            .find(|s| s.kind == IndexKind::DocIndex)
            .expect("top")
            .hash
            .clone();
        let mut bytes = Vec::new();
        assert!(corpus.lake.read_chunk_into(&top, &mut bytes));
        let mut parsed = crate::doc_index::DocIndexTop::from_bytes(&bytes).expect("top");
        // Claim a bucket hash that is not the TOC's: internally valid bytes, wrong address.
        // The bucket is the one a hit actually resolves to (the check is per touched bucket).
        let used = parsed.bucket_of(baseline[0].doc_id);
        parsed.buckets.set_hex(used, &"00".repeat(32));
        let tampered = parsed.to_bytes();
        let mut buffers: Vec<Vec<u8>> = vec![tampered];
        for seg in version
            .toc
            .iter()
            .filter(|s| s.kind == IndexKind::DocIndex)
            .skip(1)
        {
            let mut bytes = Vec::new();
            assert!(corpus.lake.read_chunk_into(&seg.hash, &mut bytes));
            buffers.push(bytes);
        }
        let inputs: Vec<crate::IndexInput<'_>> = buffers
            .iter()
            .map(|bytes| crate::IndexInput {
                kind: IndexKind::DocIndex,
                bytes: bytes.as_slice(),
                zone: crate::partition::PartitionStats {
                    min: 0,
                    max: 0,
                    rows: 0,
                },
            })
            .collect();
        corpus.lake.commit_indexed(&index_ref, b"", &inputs);
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(hits, baseline);
        assert!(!memory.doc_index);
        assert_eq!(memory.doc_index_fallback_reason, Some(FALLBACK_DOC_DAMAGED));
    }

    /// A malformed bucket header (a count of u64::MAX) is refused by the parser, so the search
    /// falls back with a visible reason instead of aborting the request on an allocation.
    #[test]
    fn a_malformed_doc_index_count_falls_back_instead_of_panicking() {
        let mut corpus = directory_fixture();
        let baseline = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut SearchMemoryStats::default(),
        )
        .unwrap();
        for shard in &corpus.shard_refs {
            build_shard_doc_index(&mut corpus.lake, shard).expect("doc index");
        }
        let shard = corpus.shard_refs[0].clone();
        let index_ref = doc_index_ref(&shard);
        let head = corpus.lake.resolve_ref(&index_ref).expect("index ref");
        let version = corpus.lake.get_version(&head).expect("version").clone();
        let mut buffers: Vec<Vec<u8>> = Vec::new();
        for seg in version.toc.iter().filter(|s| s.kind == IndexKind::DocIndex) {
            let mut bytes = Vec::new();
            assert!(corpus.lake.read_chunk_into(&seg.hash, &mut bytes));
            buffers.push(bytes);
        }
        // A bucket whose header says u64::MAX rows: valid magic and version, impossible count.
        let mut malformed = Vec::new();
        malformed.extend_from_slice(crate::doc_index::DOC_INDEX_BUCKET_MAGIC);
        malformed.extend_from_slice(&crate::doc_index::DOC_INDEX_VERSION.to_le_bytes());
        malformed.extend_from_slice(&u64::MAX.to_le_bytes());
        let malformed_hash: String = wirefold::crypto::blake3(&malformed)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut parsed = crate::doc_index::DocIndexTop::from_bytes(&buffers[0]).expect("top");
        let used = parsed.bucket_of(baseline[0].doc_id);
        parsed.buckets.set_hex(used, &malformed_hash);
        buffers[0] = parsed.to_bytes();
        buffers[1 + used] = malformed;
        let inputs: Vec<crate::IndexInput<'_>> = buffers
            .iter()
            .map(|bytes| crate::IndexInput {
                kind: IndexKind::DocIndex,
                bytes: bytes.as_slice(),
                zone: crate::partition::PartitionStats {
                    min: 0,
                    max: 0,
                    rows: 0,
                },
            })
            .collect();
        corpus.lake.commit_indexed(&index_ref, b"", &inputs);
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(hits, baseline);
        assert!(!memory.doc_index);
        assert_eq!(memory.doc_index_fallback_reason, Some(FALLBACK_DOC_DAMAGED));
    }

    /// A pre-index reader drops the unknown `m` TOC entries, so its recomputed version hash no
    /// longer equals the hash in `refs`/`manifests` and it REFUSES the whole lake. Rollback is
    /// therefore the pack's procedure, not a binary swap: stop the server, restore the
    /// snapshotted `refs`/`manifests`, then downgrade the binary.
    #[test]
    fn a_doc_index_version_is_not_readable_by_a_pre_index_reader() {
        let mut corpus = directory_fixture();
        for shard in &corpus.shard_refs {
            build_shard_doc_index(&mut corpus.lake, shard).expect("doc index");
        }
        for shard in &corpus.shard_refs {
            let head = corpus
                .lake
                .resolve_ref(&doc_index_ref(shard))
                .expect("doc index ref");
            let version = corpus.lake.get_version(&head).expect("version").clone();
            assert_eq!(version.content_hash(), head);
            let mut old_reader = version.clone();
            old_reader.toc.retain(|s| s.kind != IndexKind::DocIndex);
            assert_ne!(old_reader.content_hash(), head);
        }
    }

    /// Re-running the build on a current shard is a no-op: the same ref, the same index.
    #[test]
    fn the_doc_index_build_is_idempotent() {
        let mut corpus = directory_fixture();
        let shard = corpus.shard_refs[0].clone();
        let first = build_shard_doc_index(&mut corpus.lake, &shard).expect("doc index");
        let head = corpus
            .lake
            .resolve_ref(&doc_index_ref(&shard))
            .expect("ref");
        let second = build_shard_doc_index(&mut corpus.lake, &shard).expect("doc index again");
        assert_eq!(first, second);
        assert_eq!(corpus.lake.resolve_ref(&doc_index_ref(&shard)), Some(head));
    }

    /// A metadata-filtered query keeps the directory path: the pack carries no metadata.
    #[test]
    fn a_filtered_query_does_not_use_the_pack() {
        let mut corpus = directory_fixture();
        let tmp = tempfile::tempdir().unwrap();
        for shard in &corpus.shard_refs {
            build_shard_posting_pack(&mut corpus.lake, shard, tmp.path()).expect("pack");
        }
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_filtered_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
            Some(&|_| true),
        )
        .unwrap();
        assert!(!hits.is_empty());
        assert!(!memory.pack);
        assert_eq!(memory.pack_fallback_reason, None);
    }

    /// Commit a tampered term-directory version for one shard: a top chunk whose declared
    /// bucket hash names the TAMPERED bucket, plus the tampered bucket bytes at their TOC
    /// position. This is how a wrongly-written directory reaches a reader: every chunk is
    /// validly content-addressed and internally consistent — the bytes ARE what was committed —
    /// so only reader-side structural validation can catch a wrong writer.
    fn commit_tampered_bucket(lake: &mut Lorelake, shard_ref: &str, term: &str, tampered: &[u8]) {
        let blake3_hex = |bytes: &[u8]| -> String {
            wirefold::crypto::blake3(bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect()
        };
        let dir_ref = crate::corpus_ingest::term_dir_ref(shard_ref);
        let dir_head = lake.resolve_ref(&dir_ref).expect("termdir ref");
        let version = lake
            .get_version(&dir_head)
            .expect("termdir version")
            .clone();
        let dirs: Vec<&crate::IndexSegment> = version
            .toc
            .iter()
            .filter(|s| s.kind == IndexKind::TermDir)
            .collect();
        let top_hash = dirs[0].hash.clone();
        let mut top_bytes = Vec::new();
        assert!(lake.read_chunk_into(&top_hash, &mut top_bytes));
        let mut directory = crate::term_dir::TermDirectory::from_bytes(&top_bytes).expect("top");
        let bucket_ordinal = directory.bucket_of(&crate::term_dir::term_key(term));
        let position = 1 + bucket_ordinal;
        directory.buckets[bucket_ordinal] = blake3_hex(tampered);
        let mut buffers: Vec<Vec<u8>> = Vec::with_capacity(dirs.len());
        for (i, seg) in dirs.iter().enumerate() {
            buffers.push(if i == 0 {
                directory.to_bytes()
            } else if i == position {
                tampered.to_vec()
            } else {
                let mut b = Vec::new();
                assert!(lake.read_chunk_into(&seg.hash, &mut b));
                b
            });
        }
        let inputs: Vec<crate::IndexInput<'_>> = buffers
            .iter()
            .map(|bytes| crate::IndexInput {
                kind: IndexKind::TermDir,
                bytes: bytes.as_slice(),
                zone: crate::partition::PartitionStats {
                    min: 0,
                    max: 0,
                    rows: 0,
                },
            })
            .collect();
        lake.commit_indexed(&dir_ref, b"", &inputs);
    }

    /// M1: a bucket ordinal outside the directory's own segment table must fall back to the
    /// walk with a reason — never index out of bounds and never 500 the search worker.
    #[test]
    fn an_out_of_range_bucket_ordinal_falls_back_not_panics() {
        let mut corpus = directory_fixture();
        let baseline = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut SearchMemoryStats::default(),
        )
        .unwrap();
        assert!(!baseline.is_empty());
        for shard in &corpus.shard_refs {
            build_shard_term_directory(&mut corpus.lake, shard).expect("directory");
        }
        // A validly-written but wrongly-built bucket: the term is present with df 1 and a
        // wildly out-of-range segment ordinal (the reviewer's repro: len 128, index 1000047).
        let forged = crate::term_dir::Bucket {
            entries: vec![(crate::term_dir::term_key("cyclone"), 1, vec![1_000_047u32])],
        }
        .to_bytes();
        commit_tampered_bucket(&mut corpus.lake, &corpus.shard_refs[0], "cyclone", &forged);
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(
            hits, baseline,
            "the tampered directory must not change the answer"
        );
        assert!(
            !memory.addressed,
            "an out-of-range ordinal must not be trusted"
        );
        assert_eq!(
            memory.fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_DIRECTORY_DAMAGED)
        );
    }

    /// M2: a deliberately UNSORTED bucket (validly content-addressed bytes whose writer broke
    /// the order) must be REFUSED as damage — a binary search over it would miss a present
    /// term and silently narrow the result set while reporting search_path=term-directory.
    #[test]
    fn an_unsorted_bucket_falls_back_instead_of_narrowing() {
        let mut corpus = directory_fixture();
        let baseline = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut SearchMemoryStats::default(),
        )
        .unwrap();
        assert!(!baseline.is_empty());
        for shard in &corpus.shard_refs {
            build_shard_term_directory(&mut corpus.lake, shard).expect("directory");
        }
        // Two real keys in deliberately DESCENDING order (the descending comparison makes the
        // violation order-independent): a correct reader would find cyclone, a binary search
        // over the broken order may miss it and silently narrow the result set.
        let k1 = crate::term_dir::term_key("cyclone");
        let k2 = crate::term_dir::term_key("aaadecoy");
        let (first, second) = if k1 > k2 { (k1, k2) } else { (k2, k1) };
        let forged = crate::term_dir::Bucket {
            entries: vec![(first, 1, vec![0u32]), (second, 1, vec![0u32])],
        }
        .to_bytes();
        commit_tampered_bucket(&mut corpus.lake, &corpus.shard_refs[0], "cyclone", &forged);
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(
            hits, baseline,
            "the tampered bucket must not narrow the result set"
        );
        assert!(!memory.addressed, "an unsorted bucket must not be trusted");
        assert_eq!(
            memory.fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_DIRECTORY_DAMAGED)
        );
    }

    /// The negative control: a directory built for an older head must NOT be used once the shard
    /// has moved on, and the answer must still be the scan's answer.
    #[test]
    fn a_stale_directory_is_not_used() {
        let mut corpus = directory_fixture();
        for shard in &corpus.shard_refs {
            build_shard_term_directory(&mut corpus.lake, shard).expect("directory");
        }
        // One more batch lands on one shard: its head moves, its directory is now stale.
        let extra = RawRecord {
            url: "https://bom.gov.au/climate/cyclone".to_string(),
            warc_record_id: "urn:uuid:warc-bom-9".to_string(),
            warc_date: "2026-11-28T04:00:00Z".to_string(),
            html_or_text: "<html><head><title>Cyclone Bulletin</title></head><body><p>Another tropical cyclone update for the coast.</p></body></html>".to_string(),
            is_html: true,
            title: None,
        };
        let mut ingester = StreamingIngester::new(
            IngestConfig {
                tld: Some(".au".to_string()),
                host_allowlist: None,
                n_shards: 2,
                shard_prefix: "crawl_shard".to_string(),
            },
            25_000,
            None,
            Some(corpus.lake.clone()),
        );
        ingester.process_record(extra);
        let next = ingester.finish();
        corpus.lake = next.lake;

        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert!(!hits.is_empty());
        assert!(
            !memory.addressed,
            "a stale directory must fall back to the walk"
        );
        assert_eq!(
            memory.fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_STALE_HEAD)
        );
    }

    /// The fallback must never be silent: every reason a search walks instead of dereferencing
    /// is carried on the stats face the server logs and returns. Absent vs partial is decided by
    /// the ref set alone; stale by the head binding — so the reasons do not depend on walk order.
    #[test]
    fn every_fallback_reason_is_visible() {
        // No directory anywhere.
        let corpus = directory_fixture();
        let mut memory = SearchMemoryStats::default();
        search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(
            memory.fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_NO_DIRECTORY)
        );

        // A directory on one shard only: the lake is partial, whatever the walk order.
        let mut corpus = directory_fixture();
        build_shard_term_directory(&mut corpus.lake, &corpus.shard_refs[0]).expect("directory");
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert!(!hits.is_empty());
        assert!(!memory.addressed);
        assert_eq!(
            memory.fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_PARTIAL_DIRECTORY)
        );

        // Directories on every shard, then a NEW batch lands on ONE shard: the lake has a
        // directory for every ref, so the reason is the stale head, not absence or partiality.
        for shard in &corpus.shard_refs {
            build_shard_term_directory(&mut corpus.lake, shard).expect("directory");
        }
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert!(!hits.is_empty());
        assert!(memory.addressed);
        let extra = RawRecord {
            url: "https://bom.gov.au/climate/cyclone".to_string(),
            warc_record_id: "urn:uuid:warc-bom-9".to_string(),
            warc_date: "2026-11-28T04:00:00Z".to_string(),
            html_or_text:
                "<html><body><p>Cyclone watch issued for the tropical coast.</p></body></html>"
                    .to_string(),
            is_html: true,
            title: None,
        };
        let mut ingester = StreamingIngester::new(
            IngestConfig {
                tld: Some(".au".to_string()),
                host_allowlist: None,
                n_shards: 2,
                shard_prefix: "crawl_shard".to_string(),
            },
            25_000,
            None,
            Some(corpus.lake.clone()),
        );
        ingester.process_record(extra);
        corpus.lake = ingester.finish().lake;
        let mut memory = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(
            &corpus.lake,
            "crawl_shard",
            "cyclone",
            10,
            None,
            &mut memory,
        )
        .unwrap();
        assert!(!hits.is_empty());
        assert!(!memory.addressed);
        assert_eq!(
            memory.fallback_reason,
            Some(crate::corpus_ingest::FALLBACK_STALE_HEAD)
        );
    }

    /// `/lake/stats`'s health probe: absent before the build, bound to the current head after
    /// it, and stale the moment a shard's head moves.
    #[test]
    fn term_directory_health_tracks_absent_current_and_stale() {
        let mut corpus = directory_fixture();
        fn health_of(lake: &Lorelake) -> Vec<(String, bool, bool)> {
            term_directory_health(lake, "crawl_shard")
                .into_iter()
                .map(|s| (s.shard, s.directory_present, s.bound_to_current_head))
                .collect()
        }
        assert!(health_of(&corpus.lake)
            .iter()
            .all(|(_, present, _)| !present));
        for shard in &corpus.shard_refs {
            build_shard_term_directory(&mut corpus.lake, shard).expect("directory");
        }
        let after = health_of(&corpus.lake);
        assert_eq!(after.len(), 2);
        assert!(after
            .iter()
            .all(|(_, present, current)| *present && *current));

        // One more batch on one shard: that shard's directory is stale, the other still current.
        let extra = RawRecord {
            url: "https://bom.gov.au/climate/warning-2".to_string(),
            warc_record_id: "urn:uuid:warc-bom-10".to_string(),
            warc_date: "2026-11-28T05:00:00Z".to_string(),
            html_or_text: "<html><body><p>Follow-up tropical warning details.</p></body></html>"
                .to_string(),
            is_html: true,
            title: None,
        };
        let mut ingester = StreamingIngester::new(
            IngestConfig {
                tld: Some(".au".to_string()),
                host_allowlist: None,
                n_shards: 2,
                shard_prefix: "crawl_shard".to_string(),
            },
            25_000,
            None,
            Some(corpus.lake.clone()),
        );
        ingester.process_record(extra);
        corpus.lake = ingester.finish().lake;
        let stale = health_of(&corpus.lake);
        assert_eq!(
            stale.iter().filter(|(_, _, current)| !*current).count(),
            1,
            "exactly the re-fed shard went stale"
        );
    }

    fn make_warc_response_record(uri: &str, record_id: &str, date: &str, html: &str) -> Vec<u8> {
        let http_payload = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
            html.len(),
            html
        );
        format!(
            "WARC/1.0\r\nWARC-Type: response\r\nWARC-Target-URI: {}\r\nWARC-Date: {}\r\nWARC-Record-ID: <{}>\r\nContent-Length: {}\r\n\r\n{}",
            uri,
            date,
            record_id,
            http_payload.len(),
            http_payload
        ).into_bytes()
    }

    fn gzip_compress(data: &[u8]) -> Vec<u8> {
        use flate2::write::GzEncoder;
        use flate2::Compression;
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_end_to_end_warc_ingest_zero_html_s3_publish_cold_start_search_and_bench() {
        // 1. Build a multi-member gzip compressed WARC stream
        let mut warc_stream_bytes = Vec::new();

        // Record 1: AU Geoscience
        let html1 = r#"
            <!DOCTYPE html><html><head><title>Geoscience Australia Seismic Hazard</title>
            <script>window.tracker = function(){};</script>
            <style>body { color: #333; }</style>
            </head><body>
            <!-- Header navigation -->
            <nav><a href="/">Home</a></nav>
            <h1>National Seismic Hazard Assessment</h1>
            <p>Geoscience Australia delivers sovereign seismic hazard models and earthquake monitoring networks across the Australian continent to inform the building code and protect sovereign critical infrastructure.</p>
            <p>Our observatories record ground motion data to mitigate risks for public safety and disaster response teams in regional and urban Australian communities.</p>
            <footer><p>&copy; Commonwealth of Australia 2026</p></footer>
            </body></html>
        "#;
        let rec1 = make_warc_response_record(
            "https://geoscience.gov.au/seismic/hazard?utm_source=twitter&ref=feed",
            "urn:uuid:geoscience-rec-001",
            "2026-11-28T04:00:00Z",
            html1,
        );
        warc_stream_bytes.extend_from_slice(&gzip_compress(&rec1));

        // Record 2: Duplicate of Record 1 crawled via tracking link (SimHash Hamming distance 0 <= 3)
        let html2 = html1;
        let rec2 = make_warc_response_record(
            "https://geoscience.gov.au/seismic/hazard?fbclid=xyz987&mc_eid=123",
            "urn:uuid:geoscience-rec-002",
            "2026-11-28T04:05:00Z",
            html2,
        );
        warc_stream_bytes.extend_from_slice(&gzip_compress(&rec2));

        // Record 3: Non-AU site (USGS) -> must be rejected by .au TLD filter!
        let html3 = r#"
            <!DOCTYPE html><html><head><title>USGS Earthquake Hazards</title></head><body>
            <h1>United States Geological Survey</h1>
            <p>Global earthquake monitoring and hazard response.</p>
            </body></html>
        "#;
        let rec3 = make_warc_response_record(
            "https://usgs.gov/earthquakes",
            "urn:uuid:usgs-rec-003",
            "2026-11-28T04:10:00Z",
            html3,
        );
        warc_stream_bytes.extend_from_slice(&gzip_compress(&rec3));

        // Record 4: AU CSIRO Solar Research
        let html4 = r#"
            <!DOCTYPE html><html><head><title>CSIRO Solar Photovoltaics</title>
            <script>console.log("analytics");</script>
            <style>.solar { color: yellow; }</style>
            </head><body>
            <!-- banner -->
            <div class="banner">Australian Solar Technologies</div>
            <h1>Next Generation Perovskite Solar Cells</h1>
            <p>CSIRO researchers in Newcastle achieve record solar photovoltaic cell efficiency and scalable commercial battery storage.</p>
            <p>Published in Australian Energy Review.</p>
            </body></html>
        "#;
        let rec4 = make_warc_response_record(
            "https://csiro.au:443/energy/solar//pv/?gclid=9999",
            "urn:uuid:csiro-rec-004",
            "2026-11-28T04:15:00Z",
            html4,
        );
        warc_stream_bytes.extend_from_slice(&gzip_compress(&rec4));

        // 2. Ingest through streaming WARC reader
        let cursor = io::Cursor::new(warc_stream_bytes);
        let mut warc_reader = WarcStreamReader::new(cursor).unwrap();
        let mut raw_records = Vec::new();
        while let Some(r) = warc_reader.next_record().unwrap() {
            raw_records.push(r);
        }
        assert_eq!(
            raw_records.len(),
            4,
            "Must parse all 4 response records from gzip stream"
        );

        let config = IngestConfig {
            tld: Some(".au".to_string()),
            host_allowlist: None,
            n_shards: 2,
            shard_prefix: "crawl_shard".to_string(),
        };

        let t_ingest_start = Instant::now();
        let corpus = ingest_records(raw_records, &config);
        let ingest_elapsed = t_ingest_start.elapsed();

        assert_eq!(corpus.stats.docs_seen, 4);
        assert_eq!(
            corpus.stats.docs_tld_filtered, 1,
            "USGS must be filtered by .au TLD"
        );
        assert_eq!(
            corpus.stats.docs_simhash_deduped, 1,
            "Near-duplicate must be suppressed by SimHash <= 3"
        );
        assert_eq!(
            corpus.stats.docs_indexed, 2,
            "Exactly 2 sovereign AU docs must be indexed"
        );
        assert!(corpus.stats.raw_html_bytes_dropped > 0);

        // 3. Seal Lorelake to disk and ASSERT 0 BYTES OF RAW HTML PERSISTED
        let tmp_dir = tempfile::tempdir().unwrap();
        let seal_report = corpus.seal_to(tmp_dir.path()).unwrap();
        assert!(seal_report.chunks_written > 0);

        let forbidden_html_patterns = [
            "<html",
            "</html>",
            "<body",
            "</body>",
            "<script",
            "</script>",
            "<style",
            "</style>",
            "<!--",
            "<p>",
            "</p>",
            "<div>",
            "</div>",
            "<nav>",
            "</nav>",
            "<footer>",
            "window.tracker",
            "console.log",
        ];

        // Recursively inspect every file in sealed Lorelake directory
        fn check_dir_for_html(dir: &Path, forbidden: &[&str]) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.is_dir() {
                    check_dir_for_html(&path, forbidden);
                } else if path.is_file() {
                    let content = std::fs::read(&path).unwrap();
                    let content_str = String::from_utf8_lossy(&content);
                    for &pat in forbidden {
                        assert!(
                            !content_str.contains(pat),
                            "Persisted file {} MUST NOT contain raw HTML pattern '{}'",
                            path.display(),
                            pat
                        );
                    }
                }
            }
        }
        check_dir_for_html(tmp_dir.path(), &forbidden_html_patterns);

        // 4. Stand up an in-process S3 gateway
        let s3_backend = crate::s3::SharedLake::new(Lorelake::new(64, 256, 1024));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let s3_port = listener.local_addr().unwrap().port();
        drop(listener);

        let s3_addr = format!("127.0.0.1:{s3_port}");
        let s3_backend_clone = s3_backend.clone();
        tokio::spawn(async move {
            let r = crate::s3::router(s3_backend_clone);
            crate::http_stack::serve(s3_addr.as_str(), r).await.unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;

        let s3_client = crate::s3_loop::Client::from_endpoint(
            &format!("http://127.0.0.1:{s3_port}"),
            "corpus-bucket",
            "ingest-key",
            "ingest-secret",
            "us-east-1",
            2,
        )
        .unwrap();

        // 5. Publish chunks/manifest/ref via iotadb::s3_loop::publish
        let mut publish_stats = crate::s3_loop::Stats::default();
        let pub_reports = corpus
            .publish_to_s3(&s3_client, &mut publish_stats)
            .unwrap();
        assert_eq!(pub_reports.len(), 2, "Must publish both shards");
        assert!(publish_stats.bytes_uploaded > 0);

        // 6. Cold-start a fresh reader against that S3 endpoint
        let mut cold_stats = crate::s3_loop::Stats::default();
        let cold_report_0 =
            crate::s3_loop::cold_start(&s3_client, "crawl_shard_0", &mut cold_stats).unwrap();
        let cold_report_1 =
            crate::s3_loop::cold_start(&s3_client, "crawl_shard_1", &mut cold_stats).unwrap();
        assert_eq!(cold_report_0.chunks_pulled_at_start, 0);
        assert_eq!(cold_report_1.chunks_pulled_at_start, 0);

        // Combine manifests and refs into one cold lake for query
        let mut cold_lake = cold_report_0.lake;
        cold_lake.absorb(&cold_report_1.lake);

        // 7. Execute BM25 search queries across cold-started shards via query_serve
        let t_query_start = Instant::now();
        let hits_seismic = search_sharded_lake(
            &cold_lake,
            "crawl_shard",
            "seismic hazard",
            10,
            Some(&s3_client),
        )
        .unwrap();
        assert!(
            !hits_seismic.is_empty(),
            "Must find seismic hits on cold reader"
        );
        let first_seismic = &hits_seismic[0];
        assert_eq!(
            first_seismic.canonical_url,
            "https://geoscience.gov.au/seismic/hazard"
        );
        assert!(first_seismic.title.contains("Geoscience Australia"));
        assert!(first_seismic.excerpt.contains("seismic hazard models"));
        assert_eq!(first_seismic.warc_record_id, "urn:uuid:geoscience-rec-001");
        assert_eq!(first_seismic.warc_date, "2026-11-28T04:00:00Z");
        assert_eq!(first_seismic.content_sha256.len(), 64);
        assert!(first_seismic.score > 0.0);

        let hits_solar = search_sharded_lake(
            &cold_lake,
            "crawl_shard",
            "perovskite solar photovoltaic",
            10,
            Some(&s3_client),
        )
        .unwrap();
        assert!(
            !hits_solar.is_empty(),
            "Must find solar hits on cold reader"
        );
        let first_solar = &hits_solar[0];
        assert_eq!(
            first_solar.canonical_url,
            "https://csiro.au/energy/solar/pv/"
        );
        assert!(first_solar.title.contains("CSIRO Solar Photovoltaics"));
        assert_eq!(first_solar.warc_record_id, "urn:uuid:csiro-rec-004");
        assert_eq!(first_solar.warc_date, "2026-11-28T04:15:00Z");

        // 8. Benchmark warm query latency over 100 queries
        let warm_iters = 100;
        let t_warm_start = Instant::now();
        for _ in 0..warm_iters {
            let _ = search_sharded_lake(
                &cold_lake,
                "crawl_shard",
                "seismic solar",
                10,
                Some(&s3_client),
            )
            .unwrap();
        }
        let warm_duration = t_warm_start.elapsed();
        let avg_warm_latency_us = warm_duration.as_micros() as f64 / warm_iters as f64;

        // Metrics breakdown
        let lxs3_bytes_per_doc = corpus.stats.lxs3_bytes as f64 / corpus.stats.docs_indexed as f64;
        let metadata_bytes_per_doc =
            corpus.stats.metadata_bytes as f64 / corpus.stats.docs_indexed as f64;
        let dropped_html_bytes_per_doc =
            corpus.stats.raw_html_bytes_dropped as f64 / corpus.stats.docs_indexed as f64;
        let ingest_docs_per_sec =
            corpus.stats.docs_indexed as f64 / ingest_elapsed.as_secs_f64().max(0.0001);

        println!("\n=== Measured Benchmark Proof ===");
        println!("  Ingested docs:           {}", corpus.stats.docs_indexed);
        println!(
            "  Raw HTML dropped:        {} bytes ({:.1} bytes/doc)",
            corpus.stats.raw_html_bytes_dropped, dropped_html_bytes_per_doc
        );
        println!(
            "  LXS3 segment storage:    {} bytes ({:.1} bytes/doc)",
            corpus.stats.lxs3_bytes, lxs3_bytes_per_doc
        );
        println!(
            "  Metadata chunk storage:  {} bytes ({:.1} bytes/doc)",
            corpus.stats.metadata_bytes, metadata_bytes_per_doc
        );
        println!("  Raw HTML persisted:      0 bytes (ZERO raw HTML stored)");
        println!(
            "  Ingest throughput:       {:.1} docs/s",
            ingest_docs_per_sec
        );
        println!(
            "  Cold query latency:      {:.2} ms",
            t_query_start.elapsed().as_secs_f64() * 1000.0
        );
        println!(
            "  Warm query latency:      {:.2} µs (over {} iters)",
            avg_warm_latency_us, warm_iters
        );
    }

    #[test]
    fn test_simhash_4band_lsh_parity_and_50k_benchmark() {
        // 1. Parity test against brute-force linear scan
        let mut lsh_filter = SimHashFilter::new();
        let mut brute_entries: Vec<(u64, String)> = Vec::new();

        let mut rng = 0xdeadbeef_cafebabe_u64;
        let next_u64 = |state: &mut u64| -> u64 {
            *state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            *state
        };

        let mut seeds = Vec::new();
        for i in 0..1000 {
            let h = next_u64(&mut rng);
            let url = format!("https://test.example.com.au/doc/{i}");
            seeds.push((h, url));
        }

        let mut test_hashes = Vec::new();
        for (i, (h, url)) in seeds.iter().enumerate() {
            test_hashes.push((*h, url.clone()));
            if i % 5 == 0 {
                test_hashes.push((h ^ (1 << (i % 64)), format!("{url}-flip1")));
            }
            if i % 10 == 0 {
                test_hashes.push((
                    h ^ (1 << (i % 16)) ^ (1 << ((i + 1) % 16)),
                    format!("{url}-flip2"),
                ));
            }
            if i % 15 == 0 {
                test_hashes.push((h ^ (1 << 5) ^ (1 << 20) ^ (1 << 35), format!("{url}-flip3")));
            }
            if i % 20 == 0 {
                test_hashes.push((
                    h ^ (1 << 1) ^ (1 << 17) ^ (1 << 33) ^ (1 << 49),
                    format!("{url}-flip4"),
                ));
            }
        }

        for (h, url) in &test_hashes {
            let lsh_res = lsh_filter.check_or_insert(*h, url);
            let mut brute_match = None;
            for (seen_h, seen_url) in &brute_entries {
                if simhash_hamming(*h, *seen_h) <= 3 {
                    brute_match = Some(seen_url.clone());
                    break;
                }
            }
            if brute_match.is_none() {
                brute_entries.push((*h, url.clone()));
            }
            assert_eq!(
                lsh_res.is_some(),
                brute_match.is_some(),
                "LSH and brute-force must agree on near-duplicate detection for hash {:016x}",
                h
            );
        }
        assert_eq!(lsh_filter.len(), brute_entries.len());

        // 2. 50,000 inserts benchmark
        let mut bench_filter = SimHashFilter::new();
        let mut bench_rng = 0x12345678_9abcdef0_u64;
        let t_start = Instant::now();
        let mut dedup_count = 0;
        for i in 0..50_000 {
            let h = next_u64(&mut bench_rng);
            let url = format!("https://crawl.example.com.au/page/{i}");
            if bench_filter.check_or_insert(h, &url).is_some() {
                dedup_count += 1;
            }
        }
        let elapsed = t_start.elapsed();
        eprintln!(
            "\n=== SimHash 4-Band LSH Benchmark ===\n  50,000 inserts: {:?}\n  Throughput: {:.1} inserts/sec\n  Deduped: {}\n  Unique: {}",
            elapsed,
            50_000.0 / elapsed.as_secs_f64(),
            dedup_count,
            bench_filter.len()
        );
        assert!(
            elapsed.as_secs() < 3,
            "50k inserts must complete in < 3s, took {:?}",
            elapsed
        );
    }

    #[test]
    fn compaction_interruption_at_each_publication_phase_keeps_searchable_refs() {
        use crate::durable_fs::{FsOps, RealFs};
        use std::path::Path;
        struct FailRename {
            real: RealFs,
            calls: usize,
            fail: usize,
        }
        impl FsOps for FailRename {
            fn create_dir_all(&mut self, p: &Path) -> io::Result<()> {
                self.real.create_dir_all(p)
            }
            fn write_file(&mut self, p: &Path, b: &[u8]) -> io::Result<()> {
                self.real.write_file(p, b)
            }
            fn sync_file(&mut self, p: &Path) -> io::Result<()> {
                self.real.sync_file(p)
            }
            fn rename(&mut self, a: &Path, b: &Path) -> io::Result<()> {
                self.calls += 1;
                if self.calls == self.fail {
                    return Err(io::Error::other("injected crash before rename"));
                }
                self.real.rename(a, b)
            }
            fn sync_dir(&mut self, p: &Path) -> io::Result<()> {
                self.real.sync_dir(p)
            }
            fn file_len(&self, p: &Path) -> Option<u64> {
                self.real.file_len(p)
            }
        }
        for fail in 1..=3 {
            let dir = tempfile::tempdir().unwrap();
            let config = IngestConfig {
                n_shards: 1,
                ..IngestConfig::default()
            };
            let mut ingest = StreamingIngester::new(config, 1, None, None);
            for i in 0..3 {
                ingest.process_record(RawRecord {
                    url: format!("https://example.au/{i}"),
                    html_or_text: format!("cyclone unique{i} forecast"),
                    title: None,
                    is_html: false,
                    warc_record_id: format!("urn:{i}"),
                    warc_date: "2026-12-03".into(),
                });
            }
            let corpus = ingest.finish();
            corpus.seal_to(dir.path()).unwrap();
            let before =
                search_sharded_lake(&corpus.lake, "crawl_shard", "cyclone", 10, None).unwrap();
            let mut fs = FailRename {
                real: RealFs,
                calls: 0,
                fail,
            };
            assert!(compact_lake_dir_with(dir.path(), &mut fs).is_err());
            let restored = validate_lake_dir(dir.path()).unwrap();
            assert_eq!(
                before,
                search_sharded_lake(&restored, "crawl_shard", "cyclone", 10, None).unwrap()
            );
            // Retrying after an interrupted union/refs/prune sequence is safe.
            compact_lake_dir(dir.path()).unwrap();
        }
    }

    #[test]
    fn test_streaming_batch_ingest_and_resume_search() {
        let tmp = tempfile::tempdir().unwrap();
        let lake_dir = tmp.path().join("lake");

        let config = IngestConfig {
            tld: Some(".au".to_string()),
            host_allowlist: None,
            n_shards: 2,
            shard_prefix: "crawl_shard".to_string(),
        };

        // Phase 1: Ingest batch 1 with batch_docs = 2 (so flushing happens every 2 docs)
        let mut ingester1 = StreamingIngester::new(config.clone(), 2, None, None);
        let docs1 = vec![
            RawRecord {
                url: "https://bom.gov.au/forecast/melbourne".to_string(),
                warc_record_id: "urn:uuid:batch1-doc1".to_string(),
                warc_date: "2026-11-28T01:00:00Z".to_string(),
                html_or_text: "<html><head><title>BOM Melbourne Forecast</title></head><body><h1>Melbourne Weather</h1><p>Sunny conditions in Victoria.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
            RawRecord {
                url: "https://bom.gov.au/forecast/sydney".to_string(),
                warc_record_id: "urn:uuid:batch1-doc2".to_string(),
                warc_date: "2026-11-28T01:05:00Z".to_string(),
                html_or_text: "<html><head><title>BOM Sydney Forecast</title></head><body><h1>Sydney Weather</h1><p>Coastal rain showers in New South Wales.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
            RawRecord {
                url: "https://csiro.au/quantum/silicon".to_string(),
                warc_record_id: "urn:uuid:batch1-doc3".to_string(),
                warc_date: "2026-11-28T01:10:00Z".to_string(),
                html_or_text: "<html><head><title>CSIRO Quantum Silicon</title></head><body><h1>Silicon Qubit Foundry</h1><p>Quantum processor fabrication in Sydney cleanrooms.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
        ];

        for d in docs1 {
            assert!(ingester1.process_record(d));
        }
        let corpus1 = ingester1.finish();
        assert_eq!(corpus1.stats.docs_indexed, 3);
        corpus1.seal_to(&lake_dir).unwrap();

        // Phase 2: Resume from lake_dir, add batch 2
        let loaded = crate::load_from_dir(64, 256, 1024, &lake_dir)
            .unwrap()
            .expect("must load existing lake");
        let mut ingester2 = StreamingIngester::new(config.clone(), 2, None, Some(loaded));
        let docs2 = vec![
            RawRecord {
                url: "https://unsw.edu.au/ai/research".to_string(),
                warc_record_id: "urn:uuid:batch2-doc4".to_string(),
                warc_date: "2026-11-28T02:00:00Z".to_string(),
                html_or_text: "<html><head><title>UNSW AI Institute</title></head><body><h1>Machine Learning</h1><p>Autonomous neural systems and reasoning models.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
            RawRecord {
                url: "https://csiro.au/energy/batteries".to_string(),
                warc_record_id: "urn:uuid:batch2-doc5".to_string(),
                warc_date: "2026-11-28T02:05:00Z".to_string(),
                html_or_text: "<html><head><title>CSIRO Battery Storage</title></head><body><h1>Grid Battery Tech</h1><p>Scalable storage for renewable solar power.</p></body></html>".to_string(),
                is_html: true,
                title: None,
            },
        ];

        for d in docs2 {
            assert!(ingester2.process_record(d));
        }
        let corpus2 = ingester2.finish();
        assert_eq!(corpus2.stats.docs_indexed, 2);
        corpus2.seal_to(&lake_dir).unwrap();

        // Phase 3: Search across the combined multi-batch, multi-segment lake
        let combined_lake = crate::load_from_dir(64, 256, 1024, &lake_dir)
            .unwrap()
            .expect("must load combined lake");

        // Search for doc from batch 1
        let hits1 =
            search_sharded_lake(&combined_lake, "crawl_shard", "silicon cleanrooms", 5, None)
                .unwrap();
        assert!(!hits1.is_empty(), "must find batch 1 doc");
        assert_eq!(hits1[0].canonical_url, "https://csiro.au/quantum/silicon");

        // Search for doc from batch 2
        let hits2 =
            search_sharded_lake(&combined_lake, "crawl_shard", "renewable solar", 5, None).unwrap();
        assert!(!hits2.is_empty(), "must find batch 2 doc");
        assert_eq!(hits2[0].canonical_url, "https://csiro.au/energy/batteries");

        // Search for weather from batch 1
        let hits_weather =
            search_sharded_lake(&combined_lake, "crawl_shard", "melbourne forecast", 5, None)
                .unwrap();
        assert!(!hits_weather.is_empty(), "must find weather doc");
        assert_eq!(
            hits_weather[0].canonical_url,
            "https://bom.gov.au/forecast/melbourne"
        );

        // An orphan is safe to prune; batch parents are NOT. Include duplicate manifest
        // lines to demonstrate shrinking an append-heavy manifest without changing refs.
        let before_hits = search_sharded_lake(
            &combined_lake,
            "crawl_shard",
            "weather silicon neural solar",
            100,
            None,
        )
        .unwrap();
        assert_eq!(before_hits.len(), 5);
        let orphan = crate::Version {
            parents: Vec::new(),
            chunk_hashes: Vec::new(),
            total_bytes: 0,
            toc: Vec::new(),
        };
        let path = lake_dir.join("manifests");
        let original = std::fs::read_to_string(&path).unwrap();
        let orphan_line = crate::s3_loop::manifest_to_tsv(&orphan.content_hash(), &orphan);
        std::fs::write(&path, format!("{original}{original}{orphan_line}")).unwrap();
        let report = compact_lake_dir(&lake_dir).unwrap();
        eprintln!(
            "COMPACTION: {} -> {} lines; {} -> {} bytes; {} docs unchanged",
            report.manifests_before,
            report.manifests_after,
            report.bytes_before,
            report.bytes_after,
            before_hits.len()
        );
        assert!(report.manifests_after < report.manifests_before);
        let compacted = validate_lake_dir(&lake_dir).unwrap();
        assert_eq!(
            before_hits,
            search_sharded_lake(
                &compacted,
                "crawl_shard",
                "weather silicon neural solar",
                100,
                None
            )
            .unwrap()
        );
        // Compare the bounded two-pass route with the original all-segments scorer,
        // not with a private reference ranker or just the route against itself.
        let mut buffers = Vec::new();
        for name in compacted
            .list_refs()
            .iter()
            .filter(|r| r.starts_with("crawl_shard"))
        {
            let head = compacted.resolve_ref(name).unwrap();
            let version = compacted.get_version(&head).unwrap();
            assert!(
                version.parents.is_empty(),
                "compacted search reads heads only"
            );
            for seg in version.toc.iter().filter(|s| s.kind == IndexKind::Lex) {
                let mut bytes = Vec::new();
                assert!(compacted.read_chunk_into(&seg.hash, &mut bytes));
                buffers.push(bytes);
            }
        }
        let searcher = Bm25Searcher::with_parity(
            buffers
                .iter()
                .map(|b| LexBm25Segment::open(b).unwrap())
                .collect(),
            ScoringParity::RawDl,
        );
        let terms = ["weather", "silicon", "neural", "solar"];
        let reference = match searcher
            .search(&terms, SearchMode::Union, TopK::Hits(3))
            .unwrap()
        {
            crate::lex_bm25::SearchOutput::Hits(h) => h,
            _ => unreachable!(),
        };
        let mut memory = SearchMemoryStats::default();
        let bounded = search_sharded_lake_measured(
            &compacted,
            "crawl_shard",
            "weather silicon neural solar",
            3,
            None,
            &mut memory,
        )
        .unwrap();
        assert_eq!(
            bounded
                .iter()
                .map(|h| (h.doc_id, h.score))
                .collect::<Vec<_>>(),
            reference
        );
        assert!(memory.peak_segment_bytes < buffers.iter().map(Vec::len).sum::<usize>());
        assert!(memory.metadata_records_retained <= 3);
        // Pass 1 opens every segment; pass 2 re-reads only those that carry a query term.
        let carrying = buffers
            .iter()
            .filter(|b| {
                let s = LexBm25Segment::open(b).unwrap();
                terms.iter().any(|t| s.find(t).is_some())
            })
            .count();
        assert_eq!(memory.segment_reads, buffers.len() + carrying);
        // Metadata resolution stops at the versions that hold a hit, not every chunk of every version.
        let all_meta_chunks: usize = compacted
            .list_refs()
            .iter()
            .filter(|r| r.starts_with("crawl_shard"))
            .map(|n| {
                compacted
                    .get_version(&compacted.resolve_ref(n).unwrap())
                    .unwrap()
                    .chunk_hashes
                    .len()
            })
            .sum();
        assert!(
            memory.metadata_chunk_reads <= all_meta_chunks,
            "{} > {}",
            memory.metadata_chunk_reads,
            all_meta_chunks
        );
        // A 128 MiB sparse orphan blob and malformed whole-lake row table must not
        // be read or indexed by a dedicated search snapshot.
        let orphan_hash = "a".repeat(64);
        let orphan_path = lake_dir.join("chunks/aa").join("a".repeat(62));
        std::fs::create_dir_all(orphan_path.parent().unwrap()).unwrap();
        std::fs::File::create(&orphan_path)
            .unwrap()
            .set_len(128 * 1024 * 1024)
            .unwrap();
        let rows = lake_dir.join("rows");
        let saved_rows = std::fs::read(&rows).ok();
        std::fs::write(&rows, "ignored whole-lake table").unwrap();
        let head_manifests = std::fs::read_to_string(&path).unwrap();
        let orphan_version = crate::Version {
            parents: Vec::new(),
            chunk_hashes: vec![orphan_hash.clone()],
            total_bytes: 128 * 1024 * 1024,
            toc: Vec::new(),
        };
        let orphan_version_hash = orphan_version.content_hash();
        std::fs::write(
            &path,
            format!(
                "{}{}",
                head_manifests,
                crate::s3_loop::manifest_to_tsv(&orphan_version_hash, &orphan_version)
            ),
        )
        .unwrap();
        let search_only = crate::load_search_from_dir(&lake_dir).unwrap().unwrap();
        assert!(!search_only.has_chunk(&orphan_hash));
        assert!(
            search_only.get_version(&orphan_version_hash).is_none(),
            "orphan versions are not materialized"
        );
        assert_eq!(
            bounded,
            search_sharded_lake(
                &search_only,
                "crawl_shard",
                "weather silicon neural solar",
                3,
                None
            )
            .unwrap()
        );
        for buffer in &buffers {
            assert!(
                search_only
                    .get_chunk_bytes(&crate::chunk_hash(buffer))
                    .is_none(),
                "disk-backed chunks stay nonresident"
            );
        }
        eprintln!("BOUNDED SEARCH: {} segment reads, peak {} index bytes ({} total), {} retained metadata records; 128 MiB orphan ignored", memory.segment_reads, memory.peak_segment_bytes, buffers.iter().map(Vec::len).sum::<usize>(), memory.metadata_records_retained);
        std::fs::remove_file(orphan_path).unwrap();
        std::fs::write(&path, head_manifests).unwrap();
        if let Some(bytes) = saved_rows {
            std::fs::write(rows, bytes).unwrap();
        } else {
            std::fs::remove_file(rows).unwrap();
        }
        assert_eq!(
            hits1,
            search_sharded_lake(&compacted, "crawl_shard", "silicon cleanrooms", 5, None).unwrap()
        );
        assert_eq!(
            hits2,
            search_sharded_lake(&compacted, "crawl_shard", "renewable solar", 5, None).unwrap()
        );
        assert_eq!(
            hits_weather,
            search_sharded_lake(&compacted, "crawl_shard", "melbourne forecast", 5, None).unwrap()
        );
        let healthy = std::fs::read(&path).unwrap();
        std::fs::write(&path, b"corrupt\n").unwrap();
        assert!(compact_lake_dir(&lake_dir).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"corrupt\n");
        std::fs::write(path, healthy).unwrap();
    }

    // ─── Hostile-input regression tests (tier1-au-ingest crash loop, Orca item 45) ───

    /// Lines whose multibyte scalar straddles byte 120 at every possible offset.
    fn edge_lines() -> Vec<(String, String)> {
        let units: [(&str, &str); 4] = [
            ("cjk", "日"),             // 3 bytes
            ("emoji", "😀"),           // 4 bytes
            ("combining", "e\u{301}"), // 1 + 2 bytes
            ("mixed", "ü日😀"),        // 2 + 3 + 4 bytes
        ];
        let mut out = Vec::new();
        for (name, unit) in units {
            for pad in 0..5 {
                let mut line = "a".repeat(pad);
                while line.len() < 200 {
                    line.push_str(unit);
                }
                out.push((format!("{name}/pad{pad}"), line));
            }
        }
        out
    }

    #[test]
    fn truncate_to_char_boundary_every_offset() {
        for (name, line) in edge_lines() {
            for max in 0..=line.len() + 2 {
                let mut s = line.clone();
                truncate_to_char_boundary(&mut s, max);
                assert!(s.len() <= max, "{name}: len {} > {max}", s.len());
                assert!(line.starts_with(&s), "{name}: not a prefix at {max}");
                // Maximal: the next char would not have fit.
                if let Some(next) = line[s.len()..].chars().next() {
                    assert!(
                        s.len() + next.len_utf8() > max,
                        "{name}: cut too early at {max}"
                    );
                }
            }
        }
    }

    #[test]
    fn extract_html_fallback_title_multibyte_at_120_byte_edge() {
        for (name, line) in edge_lines() {
            // No <title>: the fallback title is the first text line, cut at 120 bytes.
            let html = format!("<html><body><p>{line}</p><p>second</p></body></html>");
            let doc = extract_html(&html, "https://x.au/", "x.au", "id", "2026-11-29T00:00:00Z");
            assert!(
                doc.title.len() <= MAX_FALLBACK_TITLE_BYTES,
                "{name}: title {} bytes",
                doc.title.len()
            );
            assert!(!doc.title.is_empty(), "{name}");
            assert!(
                line.starts_with(&doc.title),
                "{name}: title is not a prefix of the line"
            );
            // Whole scalars were kept: the cut lost fewer than 4 bytes.
            assert!(
                MAX_FALLBACK_TITLE_BYTES - doc.title.len() < 4,
                "{name}: cut too early"
            );
            // The text itself survived intact (no mojibake).
            assert!(doc.clean_text.starts_with(&line), "{name}: text mangled");
        }
    }

    #[test]
    fn extract_html_fallback_title_ascii_and_short_unchanged() {
        let exact = "x".repeat(120);
        let doc = extract_html(
            &format!("<p>{exact}</p>"),
            "https://x.au/",
            "x.au",
            "i",
            "d",
        );
        assert_eq!(doc.title, exact);
        let long = "y".repeat(121);
        let doc = extract_html(&format!("<p>{long}</p>"), "https://x.au/", "x.au", "i", "d");
        assert_eq!(doc.title, "y".repeat(120));
        let doc = extract_html("<p></p>", "https://x.au/", "x.au", "i", "d");
        assert_eq!(doc.title, "Untitled");
    }

    #[test]
    fn excerpt_is_char_safe_for_html_and_plain_text() {
        for (name, line) in edge_lines() {
            let html = format!("<p>{}</p>", line.repeat(20)); // > 500 chars, multibyte
            let doc = extract_html(&html, "https://x.au/", "x.au", "i", "d");
            assert!(doc.excerpt.ends_with("..."), "{name}");
            assert!(doc.excerpt.chars().count() <= EXCERPT_CHARS + 3, "{name}");

            // Plain-text (JSONL) path used to slice `[..500]` on bytes.
            let rec = RawRecord {
                url: "https://x.au/p".to_string(),
                warc_record_id: "urn:uuid:t".to_string(),
                warc_date: "2026-11-29T00:00:00Z".to_string(),
                html_or_text: line.repeat(20),
                is_html: false,
                title: None,
            };
            let mut ing = StreamingIngester::new(IngestConfig::default(), 10, None, None);
            assert!(ing.process_record(rec));
            assert_eq!(ing.stats.docs_indexed, 1, "{name}");
            let bucket = ing.shard_buckets.iter().find(|b| !b.is_empty()).unwrap();
            assert!(bucket[0].0.excerpt.ends_with("..."), "{name}");
        }
    }

    #[test]
    fn decode_html_entities_keeps_multibyte_and_is_linear() {
        assert_eq!(
            decode_html_entities("日本語 &amp; 😀 e\u{301} &#x65e5; &#26412; &bogus; &"),
            "日本語 & 😀 e\u{301} 日 本 &bogus; &"
        );
        assert_eq!(decode_html_entities("a&b;c"), "a&b;c");
        assert_eq!(decode_html_entities("é&amp;é"), "é&é");
        // A run of bare '&' with a far-away ';' must not go quadratic.
        let hostile = format!("{};", "&".repeat(300_000));
        let t = Instant::now();
        let out = decode_html_entities(&hostile);
        assert_eq!(out.len(), hostile.len());
        assert!(
            t.elapsed().as_secs() < 2,
            "entity decoder is not linear: {:?}",
            t.elapsed()
        );
    }

    #[test]
    fn warc_reader_skips_malformed_records_and_keeps_going() {
        let good1 = make_warc_response_record(
            "https://one.au/a",
            "urn:uuid:g1",
            "2026-11-29T00:00:00Z",
            "<html><head><title>One</title></head><body>first good page</body></html>",
        );
        let good2 = make_warc_response_record(
            "https://two.au/日本",
            "urn:uuid:g2",
            "2026-11-29T00:00:01Z",
            "<html><body><p>日本語のページ 😀 second good page</p></body></html>",
        );

        let mut stream: Vec<u8> = Vec::new();
        stream.extend_from_slice(&good1);
        // 1. Binary junk with invalid UTF-8 between records (read_line used to error out here).
        stream.extend_from_slice(b"\r\n\r\n\xff\xfe\x00\x80\xc3\x28junk\xf0\x28\x8c\xbc\n\n");
        // 2. A WARC header block with an invalid-UTF-8 header value.
        stream.extend_from_slice(
            b"WARC/1.0\r\nWARC-Type: response\r\nX-Bad: \xff\xfe\r\nContent-Length: 0\r\n\r\n",
        );
        // 3. A response with an absurd Content-Length (must not be allocated); its real body is
        //    shorter than claimed, so it is followed directly by the next record's bytes. Use a
        //    payload that matches the claimed size only for the *skippable* case below instead:
        let big_len = MAX_WARC_RECORD_BYTES + 1;
        stream.extend_from_slice(
            format!(
                "WARC/1.0\r\nWARC-Type: response\r\nWARC-Target-URI: https://big.au/\r\nContent-Length: {big_len}\r\n\r\n"
            )
            .as_bytes(),
        );
        stream.extend(std::iter::repeat_n(b'x', big_len));
        // 4. A response whose HTTP payload has no header terminator.
        let no_term = b"HTTP/1.1 200 OK\r\nContent-Type: text/html no blank line here";
        stream.extend_from_slice(
            format!(
                "WARC/1.0\r\nWARC-Type: response\r\nWARC-Target-URI: https://noterm.au/\r\nContent-Length: {}\r\n\r\n",
                no_term.len()
            )
            .as_bytes(),
        );
        stream.extend_from_slice(no_term);
        // 5. Non-response record is skipped without being read into memory.
        stream
            .extend_from_slice(b"WARC/1.0\r\nWARC-Type: request\r\nContent-Length: 5\r\n\r\nGET /");
        // 6. A header block that never ends (more than MAX_WARC_HEADER_LINES lines).
        stream.extend_from_slice(b"WARC/1.0\r\n");
        for i in 0..(MAX_WARC_HEADER_LINES + 10) {
            stream.extend_from_slice(format!("X-H{i}: v\r\n").as_bytes());
        }
        stream.extend_from_slice(b"\r\n");
        stream.extend_from_slice(&good2);

        for gz in [false, true] {
            let bytes = if gz {
                gzip_compress(&stream)
            } else {
                stream.clone()
            };
            let mut reader = WarcStreamReader::new(io::Cursor::new(bytes)).unwrap();
            let mut got = Vec::new();
            while let Some(r) = reader
                .next_record()
                .expect("malformed records must not be errors")
            {
                got.push(r);
            }
            assert_eq!(
                got.len(),
                2,
                "gz={gz}: both good records must survive the bad ones"
            );
            assert_eq!(got[0].url, "https://one.au/a");
            assert_eq!(got[1].url, "https://two.au/日本");
            // oversized + no-terminator + endless-header block
            assert_eq!(reader.skipped_records(), 3, "gz={gz}");

            let corpus = ingest_records(
                got,
                &IngestConfig {
                    tld: Some(".au".into()),
                    ..IngestConfig::default()
                },
            );
            assert_eq!(corpus.stats.docs_indexed, 2, "gz={gz}");
        }
    }

    #[test]
    fn warc_reader_truncated_payload_is_an_error_after_good_records() {
        let good = make_warc_response_record(
            "https://one.au/a",
            "urn:uuid:g1",
            "2026-11-29T00:00:00Z",
            "<p>fine</p>",
        );
        let cut = make_warc_response_record(
            "https://two.au/b",
            "urn:uuid:g2",
            "2026-11-29T00:00:01Z",
            "<p>this one is cut short</p>",
        );
        let mut stream = good.clone();
        stream.extend_from_slice(&cut[..cut.len() - 10]);
        let mut reader = WarcStreamReader::new(io::Cursor::new(stream)).unwrap();
        assert!(reader.next_record().unwrap().is_some());
        assert!(
            reader.next_record().is_err(),
            "truncated payload is a stream error, not a panic"
        );
    }

    /// The exact shape of the production crash: a page with no <title> whose first text line is
    /// Chinese (3-byte scalars), so byte 120 is mid-scalar. Through the real reader + ingester.
    #[test]
    fn crash_loop_regression_cjk_first_line_without_title_through_warc() {
        let line = "澳大利亚".repeat(40); // 480 bytes, byte 120 is a boundary but 121 is not
        let line = format!("a{line}"); // shift by one so 120 lands mid-scalar
        let rec = make_warc_response_record(
            "https://site.com.au/",
            "urn:uuid:cjk",
            "2026-11-06T12:00:00Z",
            &format!("<html><body><p>{line}</p></body></html>"),
        );
        let mut reader = WarcStreamReader::new(io::Cursor::new(gzip_compress(&rec))).unwrap();
        let raw = reader.next_record().unwrap().unwrap();
        let corpus = ingest_records(
            vec![raw],
            &IngestConfig {
                tld: Some(".au".into()),
                ..IngestConfig::default()
            },
        );
        assert_eq!(corpus.stats.docs_indexed, 1);
        assert_eq!(corpus.stats.docs_extract_panicked, 0);
    }

    fn wet_record(url: &str, text: &str) -> Vec<u8> {
        format!("WARC/1.0\r\nWARC-Type: conversion\r\nWARC-Target-URI: {url}\r\nWARC-Date: 2026-11-06T00:00:00Z\r\nWARC-Record-ID: <urn:uuid:wet>\r\nContent-Length: {}\r\n\r\n{text}\r\n\r\n", text.len()).into_bytes()
    }

    #[test]
    fn wet_plain_text_title_dedup_metadata_and_search() {
        let title = format!("a{}", "澳大利亚".repeat(40));
        let text =
            format!("\n  {title}  \nCyclone forecast warning coastal weather emergency shelters.");
        let mut bytes = wet_record("https://BOM.GOV.AU:443/weather?utm_source=x", &text);
        bytes.extend(wet_record("https://bom.gov.au/copy", &text));
        bytes.extend(wet_record(
            "https://foreign.com/weather",
            "Foreign weather report",
        ));
        let config = IngestConfig {
            tld: Some("AU".into()),
            ..IngestConfig::default()
        };
        let mut reader = WarcStreamReader::with_options(
            io::Cursor::new(gzip_compress(&bytes)),
            WarcMode::Wet,
            WarcFilter::from_config(&config),
        )
        .unwrap();
        let mut ingest = StreamingIngester::new(config, 1, None, None);
        let first = reader.next_record().unwrap().unwrap();
        assert!(!first.is_html);
        assert_eq!(
            first.title.as_deref(),
            Some(truncate_at_char_boundary(&title, 120))
        );
        assert_eq!(first.html_or_text, text);
        assert_eq!(first.warc_record_id, "urn:uuid:wet");
        ingest.process_record(first);
        while let Some(rec) = reader.next_record().unwrap() {
            ingest.process_record(rec);
        }
        assert_eq!(reader.records_seen_early, 1);
        let corpus = ingest.finish();
        assert_eq!(corpus.stats.docs_indexed, 1);
        assert_eq!(corpus.stats.docs_simhash_deduped, 1);
        assert_eq!(corpus.stats.raw_html_bytes_dropped, 0);
        let hits = search_sharded_lake(&corpus.lake, "crawl_shard", "cyclone", 10, None).unwrap();
        assert_eq!(hits.len(), 1);
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        corpus.seal_to(dir.path()).unwrap();
        let restored = crate::load_from_dir(64, 256, 1024, dir.path())
            .unwrap()
            .unwrap();
        assert_eq!(
            hits,
            search_sharded_lake(&restored, "crawl_shard", "cyclone", 10, None).unwrap()
        );
        for (_, chunk) in restored.chunks.chunks.iter() {
            let data = String::from_utf8_lossy(chunk);
            assert!(!data.contains("<html"));
            assert!(!data.contains("<script"));
        }
    }

    #[test]
    fn early_filter_warc_and_wet_stats_and_index_parity() {
        for wet in [false, true] {
            let mut bytes = Vec::new();
            for (url, text) in [
                (
                    "https://BoM.gov.au:443/weather",
                    "Cyclone coastal weather emergency shelters",
                ),
                (
                    "https://elsewhere.au/",
                    "Solar photovoltaic energy renewable research",
                ),
                (
                    "https://foreign.com/",
                    "Glaciers polar frozen tundra expedition",
                ),
                ("https://notau/", "Deep ocean submarine maritime navigation"),
            ] {
                bytes.extend(if wet {
                    wet_record(url, text)
                } else {
                    make_warc_response_record(
                        url,
                        "urn:uuid:parity",
                        "2026-11-06T00:00:00Z",
                        &format!("<p>{text}</p>"),
                    )
                });
            }
            if !wet {
                let not_found = make_warc_response_record(
                    "https://foreign.com/404",
                    "urn:uuid:404",
                    "date",
                    "<p>missing</p>",
                );
                bytes.extend(
                    String::from_utf8(not_found)
                        .unwrap()
                        .replace("200 OK", "404 XX")
                        .as_bytes(),
                );
                bytes.extend(b"WARC/1.0\r\nWARC-Type: response\r\nWARC-Target-URI: https://foreign.com/bad\r\nContent-Length: 4\r\n\r\njunk");
            }
            let config = IngestConfig {
                tld: Some("AU".into()),
                host_allowlist: Some(["bom.gov.au".to_string()].into_iter().collect()),
                ..IngestConfig::default()
            };
            let mode = if wet { WarcMode::Wet } else { WarcMode::Warc };
            let run = |early| {
                let mut reader = WarcStreamReader::with_options(
                    io::Cursor::new(gzip_compress(&bytes)),
                    mode,
                    if early {
                        WarcFilter::from_config(&config)
                    } else {
                        WarcFilter::default()
                    },
                )
                .unwrap();
                let mut ingest = StreamingIngester::new(config.clone(), 10, None, None);
                while let Some(rec) = reader.next_record().unwrap() {
                    ingest.process_record(rec);
                }
                ingest.stats.docs_seen += reader.records_seen_early;
                ingest.stats.docs_tld_filtered += reader.tld_filtered_early;
                ingest.stats.docs_host_filtered += reader.host_filtered_early;
                ingest.stats.warc_records_skipped += reader.skipped_records();
                ingest.finish()
            };
            let full = run(false);
            let early = run(true);
            assert_eq!(early.stats.docs_seen, full.stats.docs_seen);
            assert_eq!(early.stats.docs_seen, 4);
            assert_eq!(early.stats.docs_tld_filtered, 2);
            assert_eq!(early.stats.docs_host_filtered, 1);
            assert_eq!(early.stats.docs_tld_filtered, full.stats.docs_tld_filtered);
            assert_eq!(
                early.stats.docs_host_filtered,
                full.stats.docs_host_filtered
            );
            assert_eq!(early.stats.docs_indexed, full.stats.docs_indexed);
            assert_eq!(
                early.stats.warc_records_skipped,
                full.stats.warc_records_skipped
            );
            assert_eq!(
                early
                    .shard_refs
                    .iter()
                    .map(|r| early.lake.resolve_ref(r))
                    .collect::<Vec<_>>(),
                full.shard_refs
                    .iter()
                    .map(|r| full.lake.resolve_ref(r))
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn reader_default_response_only_and_auto_accepts_both() {
        let mut bytes = wet_record("https://one.au", "Wet title\ntext");
        bytes.extend(make_warc_response_record(
            "https://two.au",
            "id",
            "date",
            "<p>html</p>",
        ));
        let mut legacy = WarcStreamReader::new(io::Cursor::new(bytes.clone())).unwrap();
        assert!(legacy.next_record().unwrap().unwrap().is_html);
        assert!(legacy.next_record().unwrap().is_none());
        let mut auto = WarcStreamReader::with_options(
            io::Cursor::new(bytes),
            WarcMode::Auto,
            WarcFilter::default(),
        )
        .unwrap();
        assert!(!auto.next_record().unwrap().unwrap().is_html);
        assert!(auto.next_record().unwrap().unwrap().is_html);
        assert!(auto.next_record().unwrap().is_none());
    }

    #[test]
    fn early_filtered_truncated_payload_still_errors() {
        let mut bytes = wet_record("https://foreign.com/", "Title\nPayload");
        bytes.truncate(bytes.len() - 8);
        let mut reader = WarcStreamReader::with_options(
            io::Cursor::new(bytes),
            WarcMode::Wet,
            WarcFilter {
                tld: Some(".au".into()),
                ..WarcFilter::default()
            },
        )
        .unwrap();
        assert!(reader.next_record().is_err());
    }

    #[test]
    fn jsonl_hostile_lines_do_not_panic() {
        for l in [
            "",
            "{",
            "[]",
            "null",
            "{\"url\": 5}",
            "{\"url\":\"http://x.au\"}",
            "\u{0}\u{1}",
        ] {
            assert!(parse_jsonl_line(l).is_none(), "{l:?}");
        }
    }

    #[test]
    fn canonicalize_url_hostile_inputs_do_not_panic() {
        for u in [
            "http://",
            "http://:",
            "http://:80",
            "://",
            "日本://x",
            "http://[::1",
            "http://@@@/",
            "http://x.au:99999/",
            "http://x.au:/?&&&=&=#",
            "http://ex\u{301}ample.au/\u{1F600}?q=日本",
            "\u{0}",
            "http://a:b:c:d",
        ] {
            let _ = canonicalize_url(u);
        }
    }

    /// The 500k measurement: build a synthetic 500k-document lake, seal it, reload it as the
    /// server does (chunks disk-backed), then compare metadata reconstruction cold, scan vs
    /// doc-id index. Cold means the corpus chunk files were evicted from the page cache with
    /// POSIX_FADV_DONTNEED (`cold corpus data, warm binary/libc`); /proc/self/io read volumes are
    /// printed beside warm and cold so the eviction is visible, not assumed.
    ///
    /// Run explicitly: `cargo test -p iotadb --lib measure_doc_index_500k -- --ignored --nocapture`.
    /// The lake is synthetic, so the ratio is what transfers to the deployed lake; the absolute
    /// deployed number is measured there.
    #[test]
    #[ignore = "500k measurement; run explicitly with --ignored --nocapture"]
    fn measure_doc_index_500k() {
        use std::io::Write as _;
        let docs: Vec<RawRecord> = (0..500_000u64)
            .map(|i| {
                let host = format!("h{}.example.au", i % 10_000);
                let mut text = String::new();
                for j in 0..50u64 {
                    text.push_str(&format!("w{} ", (i.wrapping_mul(31).wrapping_add(j)) % 5_000));
                }
                if i % 100 == 0 { text.push_str("cyclone "); }
                if i % 50_000 == 0 { text.push_str("quokka "); }
                RawRecord {
                    url: format!("https://{host}/p/{i}"),
                    warc_record_id: format!("urn:uuid:{i:016x}"),
                    warc_date: "2026-12-09T00:00:00Z".to_string(),
                    html_or_text: format!("<html><head><title>Doc {i}</title></head><body><p>{text}</p></body></html>"),
                    is_html: true,
                    title: None,
                }
            })
            .collect();
        let config = IngestConfig {
            tld: Some(".au".to_string()),
            host_allowlist: None,
            n_shards: 4,
            shard_prefix: "crawl_shard".to_string(),
        };
        let corpus = ingest_records(docs, &config);
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("lake");
        std::fs::create_dir_all(&dir).unwrap();
        crate::seal_to_dir(&corpus.lake, &dir).unwrap();
        let shard_refs = corpus.shard_refs.clone();
        drop(corpus);

        // A tiny fadvise helper; the repo has no libc dependency and this is measurement-only.
        let helper = tmp.path().join("evict");
        let source = tmp.path().join("evict.c");
        std::fs::write(&source, r#"
#define _GNU_SOURCE
#include <fcntl.h>
#include <ftw.h>
#include <unistd.h>
static int cb(const char *p, const struct stat *s, int t, struct FTW *f) {
    (void)s; (void)f;
    if (t == FTW_F) { int fd = open(p, O_RDONLY); if (fd >= 0) { posix_fadvise(fd, 0, 0, POSIX_FADV_DONTNEED); close(fd); } }
    return 0;
}
int main(int c, char **v) { if (c < 2) return 2; sync(); return nftw(v[1], cb, 16, FTW_PHYS); }
"#).unwrap();
        let cc = std::process::Command::new("cc")
            .arg("-O2")
            .arg("-o")
            .arg(&helper)
            .arg(&source)
            .status()
            .unwrap();
        assert!(
            cc.success(),
            "the measurement needs a C compiler for the fadvise helper"
        );
        let evict = |dir: &std::path::Path| {
            assert!(std::process::Command::new(&helper)
                .arg(dir)
                .status()
                .unwrap()
                .success());
        };
        let io = || -> (u64, u64) {
            let s = std::fs::read_to_string("/proc/self/io").unwrap_or_default();
            let get = |k: &str| {
                s.lines()
                    .find_map(|l| l.strip_prefix(k))
                    .and_then(|v| v.split_whitespace().next()?.parse().ok())
                    .unwrap_or(0)
            };
            (get("rchar:"), get("read_bytes:"))
        };

        let run = |query: &str,
                   limit: usize,
                   evict: &dyn Fn(&std::path::Path),
                   io: &dyn Fn() -> (u64, u64)| {
            let lake = crate::load_search_from_dir(&dir).unwrap().expect("lake");
            evict(&dir);
            let before = io();
            let mut memory = SearchMemoryStats::default();
            let hits =
                search_sharded_lake_measured(&lake, "crawl_shard", query, limit, None, &mut memory)
                    .unwrap();
            let after = io();
            (
                hits.len(),
                memory.metadata_micros,
                memory.metadata_chunk_reads,
                memory.doc_index,
                memory.doc_index_chunk_reads,
                memory.doc_index_range_reads,
                memory.doc_index_bytes_read,
                memory.doc_index_fallback_reason,
                after.0 - before.0,
                after.1 - before.1,
            )
        };
        let report = |label: &str,
                      r: &(
            usize,
            u128,
            usize,
            bool,
            usize,
            usize,
            u64,
            Option<&'static str>,
            u64,
            u64,
        )| {
            println!(
                "{}",
                serde_json::json!({
                    "label": label, "hits": r.0, "metadata_micros": r.1, "metadata_chunk_reads": r.2,
                    "doc_index": r.3, "doc_index_chunk_reads": r.4, "doc_index_range_reads": r.5,
                    "doc_index_bytes_read": r.6, "doc_index_fallback_reason": r.7,
                    "rchar": r.8, "read_bytes": r.9,
                })
            );
        };
        for query in ["quokka", "cyclone", "zzzznotaword"] {
            report(&format!("cold scan {query}"), &run(query, 10, &evict, &io));
        }
        // Warm control: the same scan with the corpus already in the page cache.
        {
            let lake = crate::load_search_from_dir(&dir).unwrap().expect("lake");
            let mut memory = SearchMemoryStats::default();
            let hits =
                search_sharded_lake_measured(&lake, "crawl_shard", "quokka", 10, None, &mut memory)
                    .unwrap();
            println!(
                "{}",
                serde_json::json!({"label":"warm scan quokka","hits":hits.len(),"metadata_micros":memory.metadata_micros,"metadata_chunk_reads":memory.metadata_chunk_reads})
            );
        }
        let mut lake = crate::load_search_from_dir(&dir).unwrap().expect("lake");
        let status_kb = |key: &str| -> Option<u64> {
            std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix(key))
                        .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
                })
        };
        let rss_before = status_kb("VmRSS:");
        let build_started = Instant::now();
        for shard in &shard_refs {
            build_shard_doc_index(&mut lake, shard).expect("doc index");
        }
        let rss_after = status_kb("VmRSS:");
        // VmHWM is the process high-water mark, already reached before the build (the loaded
        // lake and the ingest that produced it): it is NOT the build's memory. Report the RSS
        // delta, which is what the build actually adds.
        println!(
            "{}",
            serde_json::json!({
                "label":"doc index build 500k", "shards":shard_refs.len(),
                "ms":build_started.elapsed().as_millis() as u64,
                "rss_before_kb":rss_before, "rss_after_kb":rss_after,
                "rss_delta_kb":rss_after.zip(rss_before).map(|(a,b)| a.saturating_sub(b)),
                "vm_hwm_kb":status_kb("VmHWM:"),
            })
        );
        crate::seal_to_dir(&lake, &dir).unwrap();
        drop(lake);
        for query in ["quokka", "cyclone", "zzzznotaword"] {
            report(
                &format!("cold indexed {query}"),
                &run(query, 10, &evict, &io),
            );
        }
        let _ = std::io::stdout().flush();
    }
}

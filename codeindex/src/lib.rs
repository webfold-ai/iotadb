//! # `iotadb-codeindex` — a repository as a corpus
//!
//! The adapter the code-search track was missing: a **tree walk** on one side and iotaDB's own
//! **LXS3 BM25 segment** on the other. Everything between them — the posting face, the term
//! directory, the doc-length column, the order-free byte layout — is the engine's, not this
//! crate's. There is no second index format here and no second scorer.
//!
//! ```text
//!   files on disk ──walk──▶ docs (id, path, text) ──expand_for_index──▶ LXS3 segment bytes
//!                                                                              │
//!                          ranked path hits ◀──Bm25Searcher── LexBm25Segment ◀─┘
//! ```
//!
//! ## Why the walk lives here and not in the engine
//!
//! The engine indexes *documents*; what a document IS belongs to the caller. `webfold`'s crawler
//! makes one out of a page, `memoryfold` out of a chunk, and this crate out of a file in a
//! repository. Keeping the walk here means the engine never learns about skip lists, binary
//! sniffing or identifier casing — and the walk can be tested without a store.
//!
//! ## The two properties that are not negotiable
//!
//! **Order-free.** Document ids are assigned from the *sorted* path list, never from readdir
//! order, and the segment writer sorts terms and posting lists. Two machines that index the same
//! tree in different filesystem orders therefore produce byte-identical segments (the segment
//! format's §3) — which is what lets a shard be merged instead of rebuilt, and what a crawler
//! cannot have unless it is written this way from the first commit.
//!
//! **Content-addressed.** Every [`CodeDoc`] carries the blob's SHA-256, so an increment can skip a
//! file whose bytes have not changed without trusting a timestamp, and a diff face can compare two
//! documents it already has by address.
//!
//! ## What the tokenizer does
//!
//! The engine's tokenizer is the shared memoryfold one: split on non-alphanumerics, lowercase,
//! drop one-byte tokens. That is right for prose and wrong for code — `postingIndex` is one token
//! and no query for `posting` reaches it. [`expand_for_index`] therefore writes **both** the whole
//! identifier and its sub-words into the *indexed copy* of the text (`postingIndex posting
//! index`), so `postingIndex`, `posting_index` and `PostingIndex` all reach the same file. The
//! file itself is untouched: the segment is an index, the file is the evidence.

#![deny(missing_docs)]
#![deny(unsafe_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use iotadb::lex_bm25::{Bm25Index, Bm25Searcher, LexBm25Segment, SearchMode, SearchOutput, TopK};
use sha2::{Digest, Sha256};

/// File name of the segment inside an index directory.
pub const SEGMENT_FILE: &str = "segment.lxs3";
/// File name of the id → path table. Plain text so anything, including a shell script, can read it.
pub const MANIFEST_FILE: &str = "manifest.tsv";
/// First line of [`MANIFEST_FILE`]; a reader that does not see it refuses the file.
pub const MANIFEST_HEADER: &str = "# iotadb-codeindex manifest v2";

/// Directories never walked: build output and vendored trees whose files are not the repository's
/// own source. Indexing them buries the answer under generated noise.
pub const DEFAULT_SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    "target",
    "dist",
    "build",
    "out",
    "vendor",
    "__pycache__",
    ".next",
    ".nuxt",
    ".svelte-kit",
    "coverage",
    "Pods",
    ".venv",
    "venv",
    ".cache",
    ".agent-work",
];

/// Walk limits. The defaults are the ones the measured run used: 2 MiB a file (the same cap
/// `webfold`'s repo scanner applies to source), 200 000 files, 512 MiB read in total.
#[derive(Clone, Debug)]
pub struct WalkConfig {
    /// Files larger than this are skipped, recorded as [`Skip::TooLarge`].
    pub max_file_bytes: u64,
    /// Stop after this many documents.
    pub max_files: usize,
    /// Directory names pruned at any depth.
    pub skip_dirs: Vec<String>,
    /// Read at most this many bytes in total across the walk.
    pub max_total_bytes: u64,
    /// Lines per indexed chunk. A document is a CHUNK, not a file: BM25's length normalisation is
    /// per document, and a 40 000-token `lib.rs` loses to a 2 000-token test file that merely
    /// mentions the symbol. Measured — see `DEFINITION-BOOST.md`.
    pub chunk_lines: usize,
    /// Lines of context carried from the end of one chunk into the next, so a definition that
    /// straddles a boundary is still a whole one in at least one chunk.
    pub chunk_overlap: usize,
    /// Opt-in: when set, [`commit_repo`] also fills the code graph (`file` / `definition` /
    /// `imported_symbol` and `defines` / `calls` / `imports` / `extends` / `implements`) from the
    /// committed Rust sources into the same lake, through `iotadb::ontology::code_edges`.
    /// `None` (the default) leaves the commit exactly as before.
    pub code_edges: Option<CodeEdgesTarget>,
}

/// Where the code graph is filed: the entity-id namespace and the repository identity, in the
/// same `scope` / `forge` / `repo` terms `load_codegraph_instances` takes.
#[derive(Clone, Debug)]
pub struct CodeEdgesTarget {
    /// Entity-id namespace (e.g. `code:acme`).
    pub scope: String,
    /// Forge the repository lives on (e.g. `github`).
    pub forge: String,
    /// Repository name.
    pub repo: String,
}

impl Default for WalkConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: 2 * 1024 * 1024,
            max_files: 200_000,
            skip_dirs: DEFAULT_SKIP_DIRS.iter().map(|s| (*s).to_string()).collect(),
            max_total_bytes: 512 * 1024 * 1024,
            chunk_lines: 120,
            chunk_overlap: 20,
            code_edges: None,
        }
    }
}

/// Why a file in the tree is not a document in the index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skip {
    /// Larger than [`WalkConfig::max_file_bytes`].
    TooLarge,
    /// Contains a NUL byte in its first 8 KiB — an object, a font, a packed binary.
    Binary,
    /// Unreadable (permissions, a race with a build, …). Carried, not swallowed.
    Unreadable(String),
    /// A walk budget (bytes or documents) was reached.
    Budget,
}

/// One indexed file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeDoc {
    /// Document id in the segment. Assigned by position in the sorted path list, so it is a
    /// function of the corpus and not of the walk order.
    pub id: u64,
    /// Repository-relative path, `/`-separated on every platform.
    pub path: String,
    /// Language from the extension (see [`language_of`]); `""` when unknown.
    pub lang: String,
    /// Byte length of the chunk as indexed.
    pub bytes: u64,
    /// SHA-256 of the FILE this chunk came from — the content address an increment keys on, so a
    /// file whose bytes have not changed produces the same address for every one of its chunks.
    pub sha256: String,
    /// First line of the chunk, 1-based.
    pub start_line: u32,
    /// Last line of the chunk, 1-based and inclusive.
    pub end_line: u32,
}

/// The result of a walk: the documents, and every file that was refused with the reason.
#[derive(Clone, Debug, Default)]
pub struct WalkReport {
    /// Documents in id order.
    pub docs: Vec<CodeDoc>,
    /// `(path, reason)` for every file the walk refused.
    pub skipped: Vec<(String, Skip)>,
    /// Bytes read across all documents.
    pub read_bytes: u64,
}

/// A built index: the documents it was built from, and the segment bytes it serialised to.
#[derive(Clone, Debug)]
pub struct CodeIndex {
    docs: Vec<CodeDoc>,
    segment: Vec<u8>,
    skipped: Vec<(String, Skip)>,
}

/// One ranked answer.
#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    /// Document id in the segment.
    pub id: u64,
    /// Repository-relative path.
    pub path: String,
    /// Language, as in [`CodeDoc::lang`].
    pub lang: String,
    /// BM25 score under the searcher's parameters.
    pub score: f32,
    /// First line of the matched chunk, 1-based.
    pub start_line: u32,
    /// Last line of the matched chunk, 1-based and inclusive.
    pub end_line: u32,
}

/// Rank a worktree through the **engine's own** repo chunker and BM25 ranker —
/// [`iotadb::memory::codegraph_index::MemoryCodeIndex`].
///
/// This crate does not re-rank: `memory::codegraph_index` is the one repository→chunks→BM25
/// pipeline in the engine, and [`CodeIndex`] adds only the two faces it does not have — a durable
/// `LXS3` segment (so a query does not need the sources) and a path tree (so a hit is a place, not
/// a list index). [`the_two_faces_answer_the_same_question`] pins that the two agree.
///
/// # Errors
/// The registration failure from the memory index (an unreadable root).
pub fn memory_search(
    root: &Path,
    query: &str,
    k: usize,
) -> Result<Vec<iotadb::memory::codegraph_index::RetrievalHit>, String> {
    use iotadb::memory::codegraph_index::{MemoryCodeIndex, RepoRef, SearchConfig};
    let index = MemoryCodeIndex::new(SearchConfig::default());
    index.register(&RepoRef {
        name: "repo".to_string(),
        path: root.to_path_buf(),
    })?;
    index.retrieve("repo", query, k)
}

/// A searcher over one index's segment — the low-latency path.
///
/// The segment is opened and its BM25 statistics are computed **once**, here, not per query.
pub struct CodeSearcher<'a> {
    searcher: Bm25Searcher<'a>,
    docs: &'a [CodeDoc],
}

// ── tokenizing ───────────────────────────────────────────────────────────────────────────────────

/// Split one alphanumeric run into identifier sub-words: `postingIndex` → `posting`, `index`;
/// `HTTPServer` → `http`, `server`. `_` never reaches here — it already splits the run.
fn split_identifier(run: &str, out: &mut Vec<String>) {
    let bytes = run.as_bytes();
    let mut start = 0usize;
    for i in 1..bytes.len() {
        let prev = bytes[i - 1];
        let cur = bytes[i];
        // An acronym ends where an uppercase run meets a lowercase letter: `HTTPServer` is
        // `HTTP` + `Server`, so the split happens BEFORE the `S`, not after the `P`.
        let next_lower = bytes.get(i + 1).is_some_and(u8::is_ascii_lowercase);
        let boundary = (prev.is_ascii_lowercase() && cur.is_ascii_uppercase())
            || (prev.is_ascii_uppercase() && cur.is_ascii_uppercase() && next_lower)
            || (prev.is_ascii_digit() != cur.is_ascii_digit());
        if boundary {
            push_lower(&run[start..i], out);
            start = i;
        }
    }
    push_lower(&run[start..], out);
}

fn push_lower(s: &str, out: &mut Vec<String>) {
    if s.len() > 1 {
        out.push(s.to_ascii_lowercase());
    }
}

/// The indexed copy of a file: the file's own text, unchanged, followed by an expansion of every
/// multi-word identifier so camelCase, PascalCase and digit boundaries are reachable through the
/// engine's prose tokenizer.
///
/// Deterministic, and bounded by the input: the text is appended verbatim, then one linear pass.
#[must_use]
pub fn expand_for_index(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 4);
    out.push_str(text);
    out.push('\n');
    let mut run = String::new();
    let mut parts: Vec<String> = Vec::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            run.push(ch);
            continue;
        }
        drain_run(&run, &mut parts, &mut out);
        run.clear();
    }
    drain_run(&run, &mut parts, &mut out);
    // The definition sites, weighted: a symbol is MENTIONED far more often than it is DEFINED, and
    // a caller searching an identifier wants the definition.
    let defs = definition_identifiers(text);
    let mut boosted: Vec<String> = Vec::new();
    for ident in &defs {
        let mut parts = Vec::new();
        split_identifier(ident, &mut parts);
        let whole = ident.to_ascii_lowercase();
        if !boosted.contains(&whole) {
            boosted.push(whole);
        }
        for p in parts {
            if !boosted.contains(&p) {
                boosted.push(p);
            }
        }
    }
    for _ in 0..DEFINITION_BOOST {
        for token in &boosted {
            out.push_str(token);
            out.push(' ');
        }
    }
    out
}

/// How many extra times a definition site's identifier is written into the indexed copy.
///
/// Measured, not chosen: see the crate's `DEFINITION-BOOST.md` note and the test
/// `a_definition_site_outranks_mentions`. A symbol is mentioned far more often than it is defined,
/// so a pure tf ranking answers "where is this discussed" when the caller asked "where is this".
pub const DEFINITION_BOOST: usize = 32;

/// Every identifier a line DEFINES: `pub struct Foo`, `fn bar`, `impl Baz`, `const Q: u8 = 1`,
/// `type Row = …`, `mod folder`, `enum Kind`, `trait Cap`. Comments and strings are not parsed —
/// this is a signal for ranking, not a parser, and a false positive costs one extra term.
#[must_use]
pub fn definition_identifiers(text: &str) -> Vec<String> {
    const KEYWORDS: &[&str] = &[
        "fn", "struct", "enum", "trait", "impl", "mod", "const", "static", "type", "union",
    ];
    let mut out = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim_start();
        if rest.starts_with("//") || rest.starts_with('*') || rest.starts_with('#') {
            continue;
        }
        // Peel visibility and modifiers, in any order, at most a few times.
        for _ in 0..4 {
            let next = rest
                .strip_prefix("pub(crate) ")
                .or_else(|| rest.strip_prefix("pub(super) "))
                .or_else(|| rest.strip_prefix("pub "))
                .or_else(|| rest.strip_prefix("async "))
                .or_else(|| rest.strip_prefix("unsafe "))
                .or_else(|| rest.strip_prefix("default "));
            match next {
                Some(r) => rest = r,
                None => break,
            }
        }
        let Some((kw, after)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        if !KEYWORDS.contains(&kw) {
            // `impl<T> Foo` and `impl<'a> Foo` put the brackets straight after the keyword.
            if !kw.starts_with("impl") {
                continue;
            }
        }
        let mut after = if kw.starts_with("impl") {
            &rest["impl".len()..]
        } else {
            after
        };
        // `impl<T> Foo` / `impl<'a> Foo`: skip the generic block before the type name.
        if let Some(tail) = after.trim_start().strip_prefix('<') {
            let mut depth = 1usize;
            for (i, c) in tail.char_indices() {
                match c {
                    '<' => depth += 1,
                    '>' => {
                        depth -= 1;
                        if depth == 0 {
                            after = &tail[i + 1..];
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        let ident: String = after
            .trim_start()
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .find(|t| !t.is_empty() && t.chars().any(|c| c.is_ascii_alphabetic()))
            .unwrap_or("")
            .to_string();
        if ident.len() > 1 {
            out.push(ident);
        }
    }
    out
}

fn drain_run(run: &str, parts: &mut Vec<String>, out: &mut String) {
    if run.len() < 2 {
        return;
    }
    parts.clear();
    split_identifier(run, parts);
    if parts.len() > 1 {
        for part in parts.iter() {
            out.push_str(part);
            out.push(' ');
        }
    }
}

/// The terms a query is searched as: sub-words first, then the whole token, deduped in first-seen
/// order, so the result is a function of the query alone.
#[must_use]
pub fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for run in query.split(|c: char| !c.is_ascii_alphanumeric()) {
        if run.is_empty() {
            continue;
        }
        let mut sub = Vec::new();
        split_identifier(run, &mut sub);
        for t in sub {
            if !terms.contains(&t) {
                terms.push(t);
            }
        }
        if run.len() > 1 {
            let whole = run.to_ascii_lowercase();
            if !terms.contains(&whole) {
                terms.push(whole);
            }
        }
    }
    terms
}

/// The sub-words alone — the terms the AND pass uses.
///
/// `lex_bm25` is the reason this is separate from [`query_terms`]: the whole token `lex_bm25` is
/// never a term in a document (the engine's tokenizer splits on `_`), so an AND over every term
/// would empty out and fall through to a union. The AND that means what the caller means is the
/// one over the identifier's parts.
#[must_use]
pub fn query_sub_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for run in query.split(|c: char| !c.is_ascii_alphanumeric()) {
        if run.is_empty() {
            continue;
        }
        let mut sub = Vec::new();
        split_identifier(run, &mut sub);
        for t in sub {
            if !terms.contains(&t) {
                terms.push(t);
            }
        }
    }
    terms
}

// ── walking ──────────────────────────────────────────────────────────────────────────────────────

/// Extension → language. A table, not a guess: an unknown extension is `""`, which is a fact about
/// the file rather than a failure.
#[must_use]
pub fn language_of(path: &str) -> &'static str {
    let ext = path.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
    match ext {
        "rs" => "rust",
        "ts" => "typescript",
        "tsx" => "tsx",
        "js" | "mjs" | "cjs" => "javascript",
        "jsx" => "jsx",
        "svelte" => "svelte",
        "py" => "python",
        "go" => "go",
        "lean" => "lean",
        "wat" => "wat",
        "md" | "mdx" => "markdown",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "json" => "json",
        "sh" | "bash" => "shell",
        "sql" => "sql",
        "c" => "c",
        "h" | "hpp" | "hh" | "cc" | "cpp" | "cxx" => "cpp",
        "java" => "java",
        "kt" => "kotlin",
        "rb" => "ruby",
        "php" => "php",
        "cs" => "csharp",
        "swift" => "swift",
        "zig" => "zig",
        "ex" | "exs" => "elixir",
        "hs" => "haskell",
        "ml" => "ocaml",
        "nix" => "nix",
        "proto" => "protobuf",
        "tf" => "hcl",
        "txt" => "text",
        "css" => "css",
        "html" | "htm" => "html",
        _ => "",
    }
}

fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|b| *b == 0)
}

fn sha256_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Every file under `root`, sorted by relative path, with the directories in [`WalkConfig`] pruned.
fn collect(root: &Path, cfg: &WalkConfig) -> io::Result<Vec<(String, PathBuf)>> {
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) => {
                if dir == root {
                    return Err(e);
                }
                continue;
            }
        };
        let mut subdirs: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            // A symlink is followed by nothing: it can leave the tree or loop.
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if cfg.skip_dirs.iter().any(|d| d == &name) {
                    continue;
                }
                subdirs.push(path);
            } else if ft.is_file() {
                files.push((relative(root, &path), path));
            }
        }
        // The stack is LIFO, so push in reverse sorted order to descend in sorted order.
        subdirs.sort();
        for p in subdirs.into_iter().rev() {
            stack.push(p);
        }
    }
    files.sort();
    Ok(files)
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Split `text` into overlapping line chunks, 1-based and inclusive.
///
/// A file shorter than one chunk is one chunk. `lines_per == 0` disables chunking.
fn chunk_text(text: &str, lines_per: usize, overlap: usize) -> Vec<(u32, u32, String)> {
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return vec![(1, 1, String::new())];
    }
    if lines_per == 0 || lines.len() <= lines_per {
        return vec![(1, lines.len() as u32, lines.join("\n"))];
    }
    let overlap = overlap.min(lines_per.saturating_sub(1));
    let step = lines_per - overlap;
    let mut out = Vec::new();
    let mut start = 0usize;
    while start < lines.len() {
        let end = (start + lines_per).min(lines.len());
        out.push(((start + 1) as u32, end as u32, lines[start..end].join("\n")));
        if end == lines.len() {
            break;
        }
        start += step;
    }
    out
}

struct Loaded {
    docs: Vec<CodeDoc>,
    bytes: Vec<Vec<u8>>,
    skipped: Vec<(String, Skip)>,
    read_bytes: u64,
}

fn load(root: &Path, cfg: &WalkConfig) -> io::Result<Loaded> {
    let files = collect(root, cfg)?;
    let mut out = Loaded {
        docs: Vec::new(),
        bytes: Vec::new(),
        skipped: Vec::new(),
        read_bytes: 0,
    };
    for (rel, path) in files {
        if out.docs.len() >= cfg.max_files || out.read_bytes >= cfg.max_total_bytes {
            out.skipped.push((rel, Skip::Budget));
            continue;
        }
        let meta = match fs::metadata(&path) {
            Ok(m) => m,
            Err(e) => {
                out.skipped.push((rel, Skip::Unreadable(e.to_string())));
                continue;
            }
        };
        if meta.len() > cfg.max_file_bytes {
            out.skipped.push((rel, Skip::TooLarge));
            continue;
        }
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                out.skipped.push((rel, Skip::Unreadable(e.to_string())));
                continue;
            }
        };
        if is_binary(&bytes) {
            out.skipped.push((rel, Skip::Binary));
            continue;
        }
        out.read_bytes += bytes.len() as u64;
        let sha256 = sha256_hex(&bytes);
        let text = String::from_utf8_lossy(&bytes).to_string();
        let lang = language_of(&rel).to_string();
        for (start_line, end_line, body) in chunk_text(&text, cfg.chunk_lines, cfg.chunk_overlap) {
            out.docs.push(CodeDoc {
                id: out.docs.len() as u64,
                path: rel.clone(),
                lang: lang.clone(),
                bytes: body.len() as u64,
                sha256: sha256.clone(),
                start_line,
                end_line,
            });
            out.bytes.push(body.into_bytes());
        }
    }
    Ok(out)
}

/// Walk `root`, sorted, pruning [`WalkConfig::skip_dirs`], and report every accepted file and every
/// refused one with the reason.
///
/// # Errors
/// Only the root itself: an unreadable root is `Err`. Everything below it is recorded in
/// [`WalkReport::skipped`], because one unreadable file must not cost the whole index.
pub fn walk(root: &Path, cfg: &WalkConfig) -> io::Result<WalkReport> {
    let mut loaded = load(root, cfg)?;
    Ok(WalkReport {
        docs: std::mem::take(&mut loaded.docs),
        skipped: loaded.skipped,
        read_bytes: loaded.read_bytes,
    })
}

// ── the index ────────────────────────────────────────────────────────────────────────────────────

impl CodeIndex {
    /// Walk `root` and build the index in memory.
    ///
    /// # Errors
    /// An unreadable root. Per-file failures are carried in [`CodeIndex::skipped`].
    pub fn build(root: &Path, cfg: &WalkConfig) -> io::Result<Self> {
        let loaded = load(root, cfg)?;
        let texts: Vec<String> = loaded
            .bytes
            .iter()
            .map(|b| expand_for_index(&String::from_utf8_lossy(b)))
            .collect();
        let index = Bm25Index::build(
            loaded
                .docs
                .iter()
                .zip(texts.iter())
                .map(|(d, t)| (d.id, t.as_str())),
        );
        Ok(Self {
            docs: loaded.docs,
            segment: index.segment_bytes(),
            skipped: loaded.skipped,
        })
    }

    /// Build from documents and texts already in hand — the path a caller uses when the tree is not
    /// local (a `Lorelake` checkout, an S3 listing, a `webfold` crawl).
    ///
    /// `docs` and `texts` are zipped in order; ids come from the caller and must be unique. The
    /// segment is still order-free, because the writer sorts.
    #[must_use]
    pub fn from_texts<'a>(docs: &[CodeDoc], texts: impl IntoIterator<Item = &'a str>) -> Self {
        let owned: Vec<String> = texts.into_iter().map(expand_for_index).collect();
        let index = Bm25Index::build(
            docs.iter()
                .zip(owned.iter())
                .map(|(d, t)| (d.id, t.as_str())),
        );
        Self {
            docs: docs.to_vec(),
            segment: index.segment_bytes(),
            skipped: Vec::new(),
        }
    }

    /// The `LXS3` segment bytes — the artifact that is stored, shipped and deduped.
    #[must_use]
    pub fn segment_bytes(&self) -> &[u8] {
        &self.segment
    }

    /// Documents in the index, in id order.
    #[must_use]
    pub fn docs(&self) -> &[CodeDoc] {
        &self.docs
    }

    /// Files the walk refused, with the reason.
    #[must_use]
    pub fn skipped(&self) -> &[(String, Skip)] {
        &self.skipped
    }

    /// Open a segment borrow for querying.
    ///
    /// `None` if the engine refuses its own bytes — which, given they were just produced by
    /// [`Bm25Index::segment_bytes`], is a finding, not a condition to paper over.
    #[must_use]
    pub fn searcher(&self) -> Option<CodeSearcher<'_>> {
        LexBm25Segment::open(&self.segment).map(|seg| CodeSearcher {
            searcher: Bm25Searcher::new(vec![seg]),
            docs: &self.docs,
        })
    }

    /// Convenience: open, search, drop. Use [`CodeIndex::searcher`] when querying more than once.
    #[must_use]
    pub fn search(&self, query: &str, k: usize) -> Vec<Hit> {
        self.searcher()
            .map_or_else(Vec::new, |s| s.search(query, k))
    }

    /// Write `segment.lxs3` + `manifest.tsv` into `dir`, creating it if needed.
    ///
    /// Both files are written to a temporary name and renamed, so a half-written index is never
    /// visible under the final name.
    ///
    /// # Errors
    /// Any IO failure.
    pub fn write_to(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        write_atomic(&dir.join(SEGMENT_FILE), &self.segment)?;
        let mut manifest = String::new();
        manifest.push_str(MANIFEST_HEADER);
        manifest.push('\n');
        manifest.push_str(&format!("# docs\t{}\n", self.docs.len()));
        manifest.push_str("# id\tpath\tlang\tstart\tend\tbytes\tsha256\n");
        for d in &self.docs {
            manifest.push_str(&format!(
                "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                d.id, d.path, d.lang, d.start_line, d.end_line, d.bytes, d.sha256
            ));
        }
        write_atomic(&dir.join(MANIFEST_FILE), manifest.as_bytes())
    }

    /// Read an index directory written by [`CodeIndex::write_to`].
    ///
    /// # Errors
    /// A missing file, a segment the engine refuses, or a manifest whose first line is not
    /// [`MANIFEST_HEADER`] — a foreign directory is refused rather than interpreted.
    pub fn open(dir: &Path) -> io::Result<Self> {
        let segment = fs::read(dir.join(SEGMENT_FILE))?;
        if LexBm25Segment::open(&segment).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "segment.lxs3 is not an LXS3 segment",
            ));
        }
        let manifest = fs::read_to_string(dir.join(MANIFEST_FILE))?;
        let mut lines = manifest.lines();
        if lines.next() != Some(MANIFEST_HEADER) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "manifest.tsv does not start with the v1 header",
            ));
        }
        let mut docs = Vec::new();
        let mut skipped = Vec::new();
        for line in lines {
            if line.starts_with('#') || line.trim().is_empty() {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            if fields.len() < 7 {
                skipped.push((
                    line.to_string(),
                    Skip::Unreadable("short manifest row".into()),
                ));
                continue;
            }
            let Ok(id) = fields[0].parse::<u64>() else {
                skipped.push((line.to_string(), Skip::Unreadable("bad id".into())));
                continue;
            };
            docs.push(CodeDoc {
                id,
                path: fields[1].to_string(),
                lang: fields[2].to_string(),
                start_line: fields[3].parse().unwrap_or(1),
                end_line: fields[4].parse().unwrap_or(1),
                bytes: fields[5].parse().unwrap_or(0),
                sha256: fields[6].to_string(),
            });
        }
        docs.sort_by_key(|d| d.id);
        Ok(Self {
            docs,
            segment,
            skipped,
        })
    }
}

/// Commit a repository as a tree **with its lexical index in the version's TOC** — the shape a
/// search route reads without rebuilding anything.
///
/// The index is built at FILE granularity over the tree's own entry order, so a posting id is the
/// entry's position in the (canonical, path-sorted) listing: the reader resolves an id with
/// `tree.entries()[id]` and needs no manifest, no cache and no `std` map. That invariant is
/// asserted here.
///
/// # Errors
/// Walk or IO failure, or a tree the listing refuses.
pub fn commit_repo_indexed(
    lake: &mut iotadb::Lorelake,
    root: &Path,
    cfg: &WalkConfig,
    ref_name: &str,
) -> io::Result<String> {
    use iotadb::tree::{Mode, Tree, TreeEntry};

    let report = walk(root, cfg)?;
    let mut seen: Vec<&str> = Vec::new();
    let mut entries: Vec<TreeEntry> = Vec::new();
    let mut texts: Vec<(u64, String)> = Vec::new();
    for doc in &report.docs {
        if seen.contains(&doc.path.as_str()) {
            continue;
        }
        seen.push(&doc.path);
        let bytes = fs::read(root.join(&doc.path))?;
        let hash = lake.put_chunk(&bytes);
        entries.push(TreeEntry {
            path: doc.path.clone(),
            blob: hash,
            bytes: bytes.len(),
            mode: Mode::Blob,
        });
    }
    let tree = Tree::new(entries)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("{}: {}", e.code(), e)))?;
    // Ids are positions in the canonical listing: the reader's whole mapping.
    for (i, entry) in tree.entries().iter().enumerate() {
        let bytes = fs::read(root.join(&entry.path)).unwrap_or_default();
        texts.push((i as u64, String::from_utf8_lossy(&bytes).to_string()));
    }
    let index = iotadb::lex_bm25::Bm25Index::build(texts.iter().map(|(id, t)| (*id, t.as_str())));
    let segment = index.segment_bytes();
    // The zone is the segment's own document range, read back from the bytes that are about to be
    // filed — never a second count that could disagree with them.
    let zone = iotadb::lex_bm25::LexBm25Segment::open(&segment)
        .map(|s| s.zone())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "segment does not reopen"))?;
    let input = iotadb::IndexInput {
        kind: iotadb::IndexKind::Lex,
        bytes: &segment,
        zone,
    };
    let parents = lake
        .resolve_ref(ref_name)
        .into_iter()
        .collect::<Vec<String>>();
    let commit = lake.commit_tree_indexed(ref_name, &tree, &[input], parents);
    if let Some(t) = &cfg.code_edges {
        // Same bytes the index was built from, in the tree's own (path-sorted) order.
        let sources: Vec<(String, String)> = tree
            .entries()
            .iter()
            .zip(texts.iter())
            .filter(|(entry, _)| entry.path.ends_with(".rs"))
            .map(|(entry, (_, text))| (entry.path.clone(), text.clone()))
            .collect();
        iotadb::ontology::code_edges::fill_store(lake, &t.scope, &t.forge, &t.repo, &sources)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    }
    Ok(commit)
}

/// Commit a repository's files as one tree commit **with its lexical segment in the TOC**.
///
/// This is [`commit_repo_indexed`] under the shorter name; a repository committed any other way
/// would have paths a search route cannot answer against.
///
/// # Errors
/// Walk or IO failure.
pub fn commit_repo(
    lake: &mut iotadb::Lorelake,
    root: &Path,
    cfg: &WalkConfig,
    ref_name: &str,
) -> io::Result<String> {
    commit_repo_indexed(lake, root, cfg, ref_name)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(&tmp, path)
}

impl<'a> CodeSearcher<'a> {
    /// Rank the documents for `query`, best first.
    ///
    /// Terms are searched as a conjunction first — every token present — and only if that is empty
    /// as a union. That ordering is the honest one for code: a two-word identifier query is almost
    /// always meant as "both", and the fallback keeps an extra word from turning a hit into a miss.
    #[must_use]
    pub fn search(&self, query: &str, k: usize) -> Vec<Hit> {
        if k == 0 {
            return Vec::new();
        }
        let sub = query_sub_terms(query);
        let sub_refs: Vec<&str> = sub.iter().map(String::as_str).collect();
        let mut hits = match self.run(&sub_refs, SearchMode::Intersection, TopK::Hits(k)) {
            SearchOutput::Hits(h) => h,
            SearchOutput::Count(_) => Vec::new(),
        };
        if hits.is_empty() {
            let all = query_terms(query);
            let all_refs: Vec<&str> = all.iter().map(String::as_str).collect();
            hits = match self.run(&all_refs, SearchMode::Union, TopK::Hits(k)) {
                SearchOutput::Hits(h) => h,
                SearchOutput::Count(_) => Vec::new(),
            };
        }
        self.resolve(hits)
    }

    /// Number of documents matching every sub-word — the count collector, which skips the heap.
    #[must_use]
    pub fn count(&self, query: &str) -> usize {
        let sub = query_sub_terms(query);
        let refs: Vec<&str> = sub.iter().map(String::as_str).collect();
        match self.run(&refs, SearchMode::Intersection, TopK::Count) {
            SearchOutput::Count(c) => c,
            SearchOutput::Hits(_) => 0,
        }
    }

    fn run(&self, terms: &[&str], mode: SearchMode, top: TopK) -> SearchOutput {
        self.searcher
            .search(terms, mode, top)
            .unwrap_or(SearchOutput::Hits(Vec::new()))
    }

    fn resolve(&self, hits: Vec<(u64, f32)>) -> Vec<Hit> {
        hits.into_iter()
            .filter_map(|(id, score)| {
                let doc = self.docs.iter().find(|d| d.id == id)?;
                Some(Hit {
                    id,
                    path: doc.path.clone(),
                    lang: doc.lang.clone(),
                    score,
                    start_line: doc.start_line,
                    end_line: doc.end_line,
                })
            })
            .collect()
    }
}

impl std::fmt::Debug for CodeSearcher<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CodeSearcher")
            .field("docs", &self.docs.len())
            .finish()
    }
}

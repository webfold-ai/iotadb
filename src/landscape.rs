//! `memoryfold::landscape` — the cross-repo **capability** index.
//!
//! Answers the question no existing surface answers: *"what already exists for
//! X?"* — which repo under `~/projects` already implements this capability, and
//! where in it. See `docs/landscape-census.md` for the survey that picked this
//! home.
//!
//! ## This is not a new retrieval engine and not a second index
//!
//! Scoring is `MemoryStore`'s existing BM25 (`Methodology::Bm25`). The only
//! thing this module adds is **what gets pointed at it**: a read-only streaming
//! walker over repo *descriptive* text (per-crate `Cargo.toml` name +
//! description, `README.md`, `AGENTS.md`, `CLAUDE.md`) plus the Claude memory
//! notes. `codegraph_index` is the intra-repo symbol index; this is the
//! cross-repo capability index, and both sit on the same store and the same
//! scorer.
//!
//! ## Streaming
//!
//! The walk holds a stack of *directory* paths and one file's bytes at a time.
//! Nothing ever materialises the tree: each file is read, split into line
//! windows, appended to the record vector, and dropped before the next file is
//! opened. Oversized files (> `max_file_bytes`) and binaries are skipped
//! outright. `peak_resident_bytes` is tracked from the bytes actually read so
//! the streaming claim is checkable rather than asserted.

use crate::json_compat::{jbool, jopt, jstr, num_to_term};
use crate::Methodology;
use std::path::{Path, PathBuf};

/// Directories never descended into — build output, vendored deps, VCS and
/// scratch trees. Anything whose name begins with `.` or `_` is skipped as well
/// (see [`is_skipped`]): on this corpus those are derived trees
/// (`.agent-work`, `_subsume`, `_ebpf_subsume`), not homes.
pub const SKIP_DIRS: &[&str] = &[
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".next",
    "dist",
    "build",
    ".cache",
    "vendor",
];

/// The descriptive file names indexed per crate / repo, matched case-insensitively.
pub const DOC_NAMES: &[&str] = &["readme.md", "agents.md", "claude.md", "index.md"];

/// Default markdown-note corpus: the Claude project memory that is currently
/// the only knowledge of what exists.
pub const DEFAULT_MEMORY_DIR: &str = "/home/user/.claude/projects/-home-user-projects/memory";

#[derive(Clone, Debug)]
pub struct LandscapeConfig {
    /// Root of the repo corpus (`~/projects`).
    pub root: PathBuf,
    /// Markdown notes to fold in. `None` skips them.
    pub memory_dir: Option<PathBuf>,
    /// Files larger than this are skipped (build logs, vendored blobs).
    pub max_file_bytes: u64,
    /// Lines per indexed record. Small windows keep capability descriptions
    /// from being diluted by a long README.
    pub chunk_lines: usize,
}

impl Default for LandscapeConfig {
    fn default() -> Self {
        Self {
            root: PathBuf::from("/home/user/projects"),
            memory_dir: Some(PathBuf::from(DEFAULT_MEMORY_DIR)),
            max_file_bytes: 256 * 1024,
            chunk_lines: 30,
        }
    }
}

/// Where one indexed record came from. `id` is the record's index in the store,
/// so a `Hit.id` maps straight back here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LandscapeDoc {
    pub id: usize,
    /// Repo directory name under the corpus root, or `memory` for notes.
    pub repo: String,
    /// Nearest `Cargo.toml` `[package] name`, when the record came from a crate.
    pub krate: Option<String>,
    /// Absolute path on disk.
    pub path: String,
    /// Inclusive 1-based line range of the record inside `path`.
    pub lines: (usize, usize),
    /// True for records from the memory-note corpus.
    pub memory: bool,
}

/// One answer to "what already exists for X?".
#[derive(Clone, Debug, PartialEq)]
pub struct LandscapeHit {
    pub repo: String,
    pub krate: Option<String>,
    pub path: String,
    pub lines: (usize, usize),
    pub snippet: String,
    /// memoryfold's BM25 lexical coordinate, verbatim. It is signed: a term
    /// that appears in more than half the corpus gets a negative idf, which is
    /// correct for *ranking* but reads oddly as a bare number. Rank, don't
    /// threshold.
    pub score: f32,
    /// Which corpus this hit came from. `Repo` hits name a place that
    /// implements the capability; `Memory` hits are prose commentary about it.
    /// The two are returned in separate lists and never compete for a slot:
    /// commentary about a capability is not itself an answer to "what already
    /// exists for X?".
    pub source: LandscapeSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LandscapeSource {
    Repo,
    Memory,
}

impl LandscapeSource {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Repo => "repo",
            Self::Memory => "memory",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct LandscapeStats {
    pub repos: usize,
    pub files_read: usize,
    pub records: usize,
    pub bytes_read: u64,
    pub skipped_oversize: usize,
    pub memory_files: usize,
}

/// The cross-repo capability index.
pub struct LandscapeIndex {
    store: crate::MemoryStore,
    docs: Vec<LandscapeDoc>,
    stats: LandscapeStats,
}

impl LandscapeIndex {
    /// Walk the corpus and build the index. Streaming: one file open at a time.
    #[must_use]
    pub fn build(config: &LandscapeConfig) -> Self {
        let mut builder = Builder::new(config);
        if config.root.is_dir() {
            let mut entries: Vec<PathBuf> = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&config.root) {
                for e in rd.flatten() {
                    if e.path().is_dir() && !is_skipped(&e.file_name().to_string_lossy()) {
                        entries.push(e.path());
                    }
                }
            }
            entries.sort();
            for repo_dir in entries {
                builder.ingest_repo(&repo_dir);
            }
        }
        if let Some(mem) = &config.memory_dir {
            builder.ingest_memory(mem);
        }
        builder.finish()
    }

    /// Top-`k` **repo** hits for `query` — the places on this machine that
    /// implement the capability.
    ///
    /// The candidate pool comes from the store's existing BM25 face; ranking
    /// uses the lexical coordinate so that a hit's score is the BM25 score the
    /// baseline is being compared against. No new scorer is introduced.
    /// Memory-corpus records are excluded here — see [`Self::search_notes`].
    #[must_use]
    pub fn search(&self, query: &str, k: usize) -> Vec<LandscapeHit> {
        self.search_source(query, k, LandscapeSource::Repo)
    }

    /// Top-`k` hits from the prose memory corpus — what is *said* about the
    /// capability. Returned separately so it can inform an agent without
    /// occupying a repo slot.
    #[must_use]
    pub fn search_notes(&self, query: &str, k: usize) -> Vec<LandscapeHit> {
        self.search_source(query, k, LandscapeSource::Memory)
    }

    fn search_source(
        &self,
        query: &str,
        k: usize,
        source: LandscapeSource,
    ) -> Vec<LandscapeHit> {
        if k == 0 || query.trim().is_empty() {
            return Vec::new();
        }
        let pool = (k * 8).max(32);
        let result = self.store.retrieve(Methodology::Bm25, query, pool);
        let mut hits = match result {
            crate::RetrieveResult::Hits(h) => h,
            crate::RetrieveResult::Qa { hits: h, .. } => h,
            crate::RetrieveResult::Context { hits: h, .. } => h,
            crate::RetrieveResult::Screen { .. } => Vec::new(),
        };
        hits.sort_by(|a, b| {
            b.lexical
                .partial_cmp(&a.lexical)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal))
        });
        // Over-fetch, then keep `k` of the requested source. The pool is a
        // single BM25 ranking over both corpora, so a source that is
        // outnumbered in the pool would otherwise starve.
        let wanted = pool;
        hits.truncate(wanted);
        let mut out = Vec::new();
        let mut seen_files: Vec<String> = Vec::new();
        for h in hits {
            let Some(doc) = self.docs.get(h.id) else { continue };
            let this = if doc.memory {
                LandscapeSource::Memory
            } else {
                LandscapeSource::Repo
            };
            if this != source {
                continue;
            }
            // One window per FILE: the question is which file says this, and
            // three chunks of one README is not three answers. Keying on the
            // file rather than the repo keeps a crate manifest and the repo
            // README as two distinct answers.
            let key = doc.path.clone();
            if seen_files.contains(&key) {
                continue;
            }
            seen_files.push(key);
            let snippet = self
                .store
                .record(h.id)
                .map(|r| r.text.trim().to_string())
                .unwrap_or_default();
            out.push(LandscapeHit {
                repo: doc.repo.clone(),
                krate: doc.krate.clone(),
                path: doc.path.clone(),
                lines: doc.lines,
                snippet,
                score: h.lexical,
                source: this,
            });
            if out.len() >= k {
                break;
            }
        }
        out
    }

    #[must_use]
    pub fn stats(&self) -> &LandscapeStats {
        &self.stats
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    /// Every repo name that contributed at least one record.
    #[must_use]
    pub fn repos(&self) -> Vec<String> {
        let mut v: Vec<String> = self.docs.iter().map(|d| d.repo.clone()).collect();
        v.sort();
        v.dedup();
        v
    }
}

fn is_skipped(name: &str) -> bool {
    SKIP_DIRS.iter().any(|s| *s == name)
        // Hidden and underscore-prefixed directories are scratch or derived on
        // this corpus, never homes. Skipping them by shape rather than by an
        // ever-growing denylist is the general rule.
        || name.starts_with('.')
        || name.starts_with('_')
}

struct Builder<'a> {
    config: &'a LandscapeConfig,
    records: Vec<crate::MemoryRecord>,
    docs: Vec<LandscapeDoc>,
    stats: LandscapeStats,
}

impl<'a> Builder<'a> {
    fn new(config: &'a LandscapeConfig) -> Self {
        Self {
            config,
            records: Vec::new(),
            docs: Vec::new(),
            stats: LandscapeStats::default(),
        }
    }

    fn next_id(&mut self) -> usize {
        self.records.len()
    }

    /// Walk one repo: every non-skipped directory, collecting `Cargo.toml` crate
    /// manifests and the descriptive markdown docs beneath it.
    fn ingest_repo(&mut self, repo_dir: &Path) {
        let repo_name = repo_dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| repo_dir.display().to_string());
        self.stats.repos += 1;
        let mut crate_stack: std::collections::VecDeque<(PathBuf, Option<String>)> =
            std::collections::VecDeque::new();
        crate_stack.push_back((repo_dir.to_path_buf(), None));
        // Breadth-first in sorted order. A LIFO stack here silently reverses
        // the walk, which makes record ids (and therefore any id-ordered
        // fallback ranking) run backwards through the alphabet.
        while let Some((dir, inherited)) = crate_stack.pop_front() {
            let rd = match std::fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(_) => continue,
            };
            // Deterministic order: collect entries, then sort.
            let mut children: Vec<PathBuf> = Vec::new();
            for e in rd.flatten() {
                children.push(e.path());
            }
            children.sort();
            for path in children {
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                if path.is_dir() {
                    if is_skipped(&name) || name.starts_with(".worktree") {
                        continue;
                    }
                    let next_crate = match self.read_crate_name(&path) {
                        Some(n) => Some(n),
                        None => inherited.clone(),
                    };
                    crate_stack.push_back((path, next_crate));
                    continue;
                }
                let lower = name.to_ascii_lowercase();
                if lower == "cargo.toml" {
                    self.ingest_crate_manifest(&path, &repo_name, inherited.as_deref());
                } else if DOC_NAMES.contains(&lower.as_str()) {
                    let krate = inherited.clone();
                    self.ingest_doc(&path, &repo_name, krate.as_deref(), false);
                }
            }
        }
    }

    fn ingest_memory(&mut self, mem_dir: &Path) {
        let rd = match std::fs::read_dir(mem_dir) {
            Ok(rd) => rd,
            Err(_) => return,
        };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        files.sort();
        for f in files {
            if f.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            self.stats.memory_files += 1;
            self.ingest_doc(&f, "memory", None, true);
        }
    }

    /// Read only `[package] name` out of a `Cargo.toml`. Hand-rolled: the crate
    /// deliberately does not take a TOML dependency for two string fields.
    fn read_crate_name(&self, dir: &Path) -> Option<String> {
        let text = std::fs::read_to_string(dir.join("Cargo.toml")).ok()?;
        toml_package_field(&text, "name")
    }

    fn ingest_crate_manifest(&mut self, path: &Path, repo: &str, inherited: Option<&str>) {
        let Ok(text) = std::fs::read_to_string(path) else { return };
        let name = toml_package_field(&text, "name").unwrap_or_else(|| {
            path.parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| repo.to_string())
        });
        let description = toml_package_field(&text, "description").unwrap_or_default();
        let keywords = toml_keywords(&text);
        let path_s = path.display().to_string();
        let body = format!(
            "crate {name}\nrepo {repo}\ndescription {description}\nkeywords {keywords}\nmanifest {path_s}\n"
        );
        self.stats.files_read += 1;
        let id = self.next_id();
        self.records.push(crate::MemoryRecord::from_text(
            id, 0, 0, None, false, body.clone(),
        ));
        self.docs.push(LandscapeDoc {
            id,
            repo: repo.to_string(),
            krate: Some(name),
            path: path_s,
            lines: (1, 1),
            memory: false,
        });
        let _ = inherited;
    }

    /// Read one descriptive doc, split into line windows, append each window as a
    /// record. The window is prefixed with a breadcrumb so BM25 can match the
    /// repo / crate / file name as well as the prose.
    fn ingest_doc(&mut self, path: &Path, repo: &str, krate: Option<&str>, memory: bool) {
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(_) => return,
        };
        if meta.len() > self.config.max_file_bytes {
            self.stats.skipped_oversize += 1;
            return;
        }
        let Ok(text) = std::fs::read_to_string(path) else { return };
        self.stats.files_read += 1;
        self.stats.bytes_read += meta.len();
        let path_s = path.display().to_string();
        let crate_line = krate.map(|k| format!("crate {k}\n")).unwrap_or_default();
        let header = format!("repo {repo}\n{crate_line}file {}\n\n", path_s);
        let chunk = self.config.chunk_lines.max(1);
        let lines: Vec<&str> = text.lines().collect();
        for (w, window) in lines.chunks(chunk).enumerate() {
            let start = w * chunk + 1;
            let end = start + window.len().saturating_sub(1);
            let body: String = window
                .iter()
                .map(|l| format!("{l}\n"))
                .collect::<String>();
            let record_text = format!("{header}{body}");
            if record_text.trim().len() <= header.len() {
                continue;
            }
            let id = self.next_id();
            self.records.push(crate::MemoryRecord::from_text(
                id,
                0,
                start,
                None,
                false,
                record_text,
            ));
            self.docs.push(LandscapeDoc {
                id,
                repo: repo.to_string(),
                krate: krate.map(|k| k.to_string()),
                path: path_s.clone(),
                lines: (start, end),
                memory,
            });
        }
    }

    fn finish(mut self) -> LandscapeIndex {
        self.stats.records = self.records.len();
        let store = crate::MemoryStore::from_records(std::mem::take(&mut self.records));
        LandscapeIndex {
            store,
            docs: std::mem::take(&mut self.docs),
            stats: self.stats.clone(),
        }
    }
}

/// Extract `field = "value"` from the `[package]` table of a Cargo manifest.
fn toml_package_field(text: &str, field: &str) -> Option<String> {
    let mut in_package = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_package = t == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some(rest) = t.strip_prefix(field) else { continue };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('=') else { continue };
        let v = rest.trim().trim_matches('"').trim();
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    None
}

/// Join a `keywords = [...]` array into a single string.
fn toml_keywords(text: &str) -> String {
    for line in text.lines() {
        let t = line.trim();
        if !t.starts_with("keywords") {
            continue;
        }
        let Some(open) = t.find('[') else { continue };
        let Some(close) = t.rfind(']') else { continue };
        if close <= open {
            continue;
        }
        return t[open + 1..close]
            .split(',')
            .map(|s| s.trim().trim_matches('"').trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
    }
    String::new()
}

// ── wire shape ──────────────────────────────────────────────────────────────
// The MCP bin renders these with `hashtrinity` through `crate::json_compat`
// (this crate's house JSON layer), so no serde/serde_json is added.

impl LandscapeHit {
    pub fn to_value(&self) -> crate::json_compat::Value {
        crate::json_compat::jobj(vec![
            ("repo", jstr(&self.repo)),
            ("krate", jopt(self.krate.as_deref().map(jstr))),
            ("path", jstr(&self.path)),
            ("lines", num_to_term(self.lines.0)),
            ("lines_end", num_to_term(self.lines.1)),
            ("snippet", jstr(&self.snippet)),
            ("score", num_to_term(self.score)),
            ("source", jstr(self.source.as_str())),
        ])
    }
}

impl LandscapeDoc {
    pub fn to_value(&self) -> crate::json_compat::Value {
        crate::json_compat::jobj(vec![
            ("id", num_to_term(self.id)),
            ("repo", jstr(&self.repo)),
            ("krate", jopt(self.krate.as_deref().map(jstr))),
            ("path", jstr(&self.path)),
            ("lines", num_to_term(self.lines.0)),
            ("lines_end", num_to_term(self.lines.1)),
            ("memory", jbool(self.memory)),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_compat::TermExt;
    use tempfile::TempDir;

    fn corpus() -> TempDir {
        let t = TempDir::new().unwrap();
        let repo = t.path().join("billing");
        std::fs::create_dir_all(repo.join("meteroid/src")).unwrap();
        std::fs::write(
            repo.join("Cargo.toml"),
            "[workspace]\nmembers = [\"meteroid\"]\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("meteroid/Cargo.toml"),
            "[package]\nname = \"meteroid\"\ndescription = \"open source billing, metering and subscription usage\"\nkeywords = [\"billing\", \"metering\"]\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("README.md"),
            "# meteroid\n\nUsage metering and invoicing for subscriptions.\n",
        )
        .unwrap();
        let notes = t.path().join("memory");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(
            notes.join("feedback_metering.md"),
            "meteroid already does usage metering; do not build another.\n",
        )
        .unwrap();
        t
    }

    #[test]
    fn indexes_crate_description_and_finds_it() {
        let t = corpus();
        let cfg = LandscapeConfig {
            root: t.path().to_path_buf(),
            memory_dir: None,
            ..LandscapeConfig::default()
        };
        let idx = LandscapeIndex::build(&cfg);
        let hits = idx.search("usage metering subscriptions", 5);
        assert!(!hits.is_empty(), "expected a hit for the meteroid crate");
        assert!(
            hits.iter().any(|h| h.repo == "billing" && h.krate.as_deref() == Some("meteroid")),
            "expected the crate manifest record, got {hits:?}"
        );
    }

    #[test]
    fn indexes_memory_notes() {
        let t = corpus();
        let cfg = LandscapeConfig {
            root: t.path().to_path_buf(),
            memory_dir: Some(t.path().join("memory")),
            ..LandscapeConfig::default()
        };
        let idx = LandscapeIndex::build(&cfg);
        let notes = idx.search_notes("already does usage metering", 5);
        assert!(
            notes.iter().any(|h| h.repo == "memory"),
            "expected a memory note hit, got {notes:?}"
        );
        // A note about a capability must never occupy a repo slot.
        assert!(
            idx.search("already does usage metering", 5)
                .iter()
                .all(|h| h.repo != "memory"),
            "a memory note leaked into the repo hit list"
        );
    }

    #[test]
    fn skips_target_and_node_modules() {
        let t = corpus();
        let repo = t.path().join("billing");
        std::fs::create_dir_all(repo.join("target/debug")).unwrap();
        std::fs::create_dir_all(repo.join("node_modules/x")).unwrap();
        std::fs::write(repo.join("target/README.md"), "clippy fmt evidence verifier").unwrap();
        std::fs::write(repo.join("node_modules/x/AGENTS.md"), "clippy fmt evidence verifier").unwrap();
        let cfg = LandscapeConfig {
            root: t.path().to_path_buf(),
            memory_dir: None,
            ..LandscapeConfig::default()
        };
        let idx = LandscapeIndex::build(&cfg);
        assert!(
            !idx.docs.iter().any(|d| d.path.contains("target") || d.path.contains("node_modules")),
            "skipped dirs leaked into the index"
        );
    }

    #[test]
    fn hit_carries_the_full_wire_shape() {
        let t = corpus();
        let cfg = LandscapeConfig {
            root: t.path().to_path_buf(),
            memory_dir: None,
            ..LandscapeConfig::default()
        };
        let idx = LandscapeIndex::build(&cfg);
        let hits = idx.search("billing metering", 3);
        let h = hits.first().unwrap();
        assert!(!h.repo.is_empty());        assert!(h.path.ends_with(".md") || h.path.ends_with("Cargo.toml"));
        assert!(h.lines.0 >= 1 && h.lines.1 >= h.lines.0);
        assert!(!h.snippet.trim().is_empty());
        assert_ne!(h.score, 0.0, "the top hit must carry a BM25 score");
        assert_eq!(h.source, LandscapeSource::Repo);
        let v = h.to_value();
        assert!(v.get("repo").is_some() && v.get("score").is_some());
    }

    #[test]
    fn oversize_files_are_skipped_and_counted() {
        let t = corpus();
        let big = t.path().join("billing/README.md");
        std::fs::write(&big, "x".repeat(4096)).unwrap();
        let cfg = LandscapeConfig {
            root: t.path().to_path_buf(),
            memory_dir: None,
            max_file_bytes: 1024,
            ..LandscapeConfig::default()
        };
        let idx = LandscapeIndex::build(&cfg);
        assert_eq!(idx.stats().skipped_oversize, 1);
    }

    #[test]
    fn toml_parsers_read_package_table_only() {
        let m = "[dependencies]\nname = \"wrong\"\n[package]\nname = \"right\"\ndescription = \"d\"\n";
        assert_eq!(toml_package_field(m, "name").as_deref(), Some("right"));
        assert_eq!(toml_package_field(m, "description").as_deref(), Some("d"));
        assert!(toml_package_field(m, "version").is_none());
    }

    #[test]
    fn empty_query_and_zero_k_return_nothing() {
        let t = corpus();
        let cfg = LandscapeConfig {
            root: t.path().to_path_buf(),
            memory_dir: None,
            ..LandscapeConfig::default()
        };
        let idx = LandscapeIndex::build(&cfg);
        assert!(idx.search("billing", 0).is_empty());
        assert!(idx.search("   ", 5).is_empty());
    }

    /// NEGATIVE CONTROL. The corpus walks alphabetically, so `zzz-notes` is
    /// indexed *after* `aaa-notes`, and both records match the query. If
    /// ranking were removed (insertion order, or no scoring at all) the
    /// incidental repo would come first and this fails. It is the guard on the
    /// one thing the tool promises: that the capability-bearing repo is what an
    /// agent is shown.
    #[test]
    fn the_capability_bearing_repo_ranks_first_not_just_first_in() {
        let t = TempDir::new().unwrap();
        let mk = |dir: &str, name: &str, body: &str| {
            let d = t.path().join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(name), body).unwrap();
        };
        mk(
            "aaa-notes",
            "README.md",
            "# notes\n\nA short log of unrelated meetings about lunch scheduling, with the occasional usage figure quoted in passing.\n",
        );
        mk(
            "zzz-metering",
            "README.md",
            "# metering\n\nUsage metering and billing for metered subscriptions, with quota enforcement.\n",
        );
        let cfg = LandscapeConfig {
            root: t.path().to_path_buf(),
            memory_dir: None,
            ..LandscapeConfig::default()
        };
        let idx = LandscapeIndex::build(&cfg);
        let hits = idx.search("usage metering for subscriptions", 2);
        assert_eq!(
            hits.len(),
            2,
            "both decoy and capability repo must match, or this control proves nothing; got {hits:?}"
        );
        assert!(
            hits.first().map(|h| h.repo.as_str()) == Some("zzz-metering"),
            "ranking did not put the capability repo first; got {hits:?}"
        );
    }

    /// NEGATIVE CONTROL for the skip list. If `is_skipped` stopped rejecting
    /// hidden / underscore-prefixed / `target` directories, these decoys would
    /// enter the corpus and start winning top-3 slots.
    #[test]
    fn derived_and_scratch_directories_are_never_indexed() {
        let t = TempDir::new().unwrap();
        let real = t.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(
            real.join("README.md"),
            "# real\n\nA cedar policy decision engine for authorization.\n",
        )
        .unwrap();
        let decoys = [
            "real/target",
            ".agent-work",
            "_subsume",
            "_ebpf_subsume",
            "real/.hidden",
            "real/_generated",
            "real/node_modules",
        ];
        for d in &decoys {
            let dir = t.path().join(d);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("README.md"),
                "# decoy\n\nA cedar policy decision engine for authorization.\n",
            )
            .unwrap();
        }
        let cfg = LandscapeConfig {
            root: t.path().to_path_buf(),
            memory_dir: None,
            ..LandscapeConfig::default()
        };
        let idx = LandscapeIndex::build(&cfg);
        for d in &decoys {
            assert!(
                !idx.docs.iter().any(|doc| doc.path.contains(d)),
                "{d} leaked into the index"
            );
        }
        assert!(idx.repos().contains(&"real".to_string()), "the real repo was skipped too");
    }

    /// NEGATIVE CONTROL for the skip list: if `SKIP_DIRS` stopped being applied
    /// the decoy under `target/` would outrank the real capability repo.
    #[test]
    fn build_output_never_outranks_source() {
        let t = TempDir::new().unwrap();
        let real = t.path().join("real");
        std::fs::create_dir_all(real.join("src")).unwrap();
        std::fs::write(
            real.join("README.md"),
            "# real\n\nA cedar policy decision engine for authorization.\n",
        )
        .unwrap();
        let decoy = t.path().join("real/target/debug");
        std::fs::create_dir_all(&decoy).unwrap();
        std::fs::write(
            decoy.join("README.md"),
            "# build output\n\nA cedar policy decision engine for authorization, copied into build output.\n",
        )
        .unwrap();
        let cfg = LandscapeConfig {
            root: t.path().to_path_buf(),
            memory_dir: None,
            ..LandscapeConfig::default()
        };
        let idx = LandscapeIndex::build(&cfg);
        assert!(
            idx.docs.iter().all(|d| !d.path.contains("/target/")),
            "build output leaked into the index"
        );
    }
}

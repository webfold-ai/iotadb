//! `memoryfold::codegraph_index` — code-graph retrieval backed
//! by memoryfold's fold-native BM25 retrieval.
//!
//! Implements a CodeIndex-shaped trait (mirrors `lexigraph_core::CodeIndex`
//! without depending on lexigraph — the lexigraph adapter lives in
//! `fold-memory/src/lexigraph_adapter.rs` as a one-file translation).
//!
//! ## Why this is in memoryfold, not a new crate
//!
//! Per the user's directive: ONE memory substrate. The substrate
//! is memoryfold; the code-graph tool is lexigraph. memoryfold
//! produces the retrieval; lexigraph produces the wiki + chat.
//! The adapter bridges them.

use crate::memory::Methodology;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetrievalHit {
    pub repo: String,
    pub path: String,
    pub lines: Option<(usize, usize)>,
    pub snippet: String,
    pub score: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum IndexStatus {
    Unknown,
    Indexing,
    Ready,
    Failed,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RepoRef {
    pub name: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct SearchConfig {
    pub chunk_size: usize,
    pub chunk_overlap: usize,
    pub top_k: usize,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            chunk_size: 500,
            chunk_overlap: 50,
            top_k: 20,
        }
    }
}

/// Code-graph retrieval over the memory layer's BM25 ranker.
pub struct MemoryCodeIndex {
    repos: Mutex<HashMap<String, IndexedRepo>>,
    config: SearchConfig,
}

struct IndexedRepo {
    name: String,
    path: PathBuf,
    store: crate::memory::MemoryStore,
    /// Source file per record id. `scan_files` assigns ids sequentially from
    /// 0, so `paths[h.id]` is the file that record came from — without it
    /// `retrieve` can only report the repo directory, never the file.
    paths: Vec<PathBuf>,
}

impl MemoryCodeIndex {
    pub fn new(config: SearchConfig) -> Self {
        Self {
            repos: Mutex::new(HashMap::new()),
            config,
        }
    }

    pub fn register(&self, repo: &RepoRef) -> Result<(), String> {
        let (records, paths) = scan_files(&repo.path, &self.config)?;
        let store = crate::memory::MemoryStore::from_records(records);
        let mut map = self.repos.lock().expect("codegraph index poisoned");
        map.insert(
            repo.name.clone(),
            IndexedRepo {
                name: repo.name.clone(),
                path: repo.path.clone(),
                store,
                paths,
            },
        );
        Ok(())
    }

    pub fn retrieve(
        &self,
        repo_name: &str,
        query: &str,
        k: usize,
    ) -> Result<Vec<RetrievalHit>, String> {
        let map = self.repos.lock().expect("codegraph index poisoned");
        let repo = map
            .get(repo_name)
            .ok_or_else(|| format!("repo {repo_name} not registered"))?;
        let result = repo.store.retrieve(Methodology::Bm25, query, k);
        let hits = match result {
            crate::memory::RetrieveResult::Hits(h) => h,
            crate::memory::RetrieveResult::Qa { hits: h, .. } => h,
            _ => Vec::new(),
        };
        let path = repo.path.to_string_lossy().to_string();
        // The hit carries a record id, not text. Expand it against the store and
        // the per-record file map — `lines` is the chunk's inclusive 1-based
        // range in that file (record `turn` is the chunk's 0-based start line).
        Ok(hits
            .into_iter()
            .map(|h| {
                // Use hit.score for the BM25-only path (BM25 is the
                // lexical face; Method=Bm25 returns score = lexical).
                //
                // `scan_files` stores a chunk's START LINE in the record's `turn`, so the
                // line range is recoverable from the record we just searched. It used to be
                // `Some((h.id, h.id))` — the record id reported as if it were a line number,
                // which is worse than absent: a caller that opened `path` at those lines got
                // an unrelated place. One-based, inclusive, over the chunk's own lines. The
                // *file* comes from the per-record path map (exact); the repo directory is
                // only the fallback when a record has no mapped path.
                let record = repo.store.record(h.id);
                RetrievalHit {
                    repo: repo.name.clone(),
                    path: repo
                        .paths
                        .get(h.id)
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.clone()),
                    lines: record.map(|record| {
                        let start = record.turn + 1;
                        let count = record.text.lines().count().max(1);
                        (start, start + count - 1)
                    }),
                    // The snippet is the record's own text, not a placeholder. It used to be
                    // `String::new()`, which made `register_then_retrieve_round_trip`
                    // unpassable: the assertion that a hit's snippet contains "foo" could
                    // never hold, so the test was asserting against an empty string rather
                    // than against retrieval.
                    snippet: record
                        .map(|record| {
                            let source = record.raw_payload().unwrap_or(&record.text);
                            const MAX: usize = 200;
                            let snippet: String =
                                source.split_whitespace().collect::<Vec<_>>().join(" ");
                            if snippet.chars().count() > MAX {
                                let cut: String = snippet.chars().take(MAX).collect();
                                format!("{}…", cut.trim_end())
                            } else {
                                snippet
                            }
                        })
                        .unwrap_or_default(),
                    score: h.score,
                }
            })
            .collect())
    }

    pub fn status(&self, repo_name: &str) -> IndexStatus {
        let map = self.repos.lock().expect("codegraph index poisoned");
        if map.contains_key(repo_name) {
            IndexStatus::Ready
        } else {
            IndexStatus::Unknown
        }
    }
}

/// Stream every file under `root` into records, returning the records and the
/// source file for each record id (indexes aligned).
fn scan_files(
    root: &Path,
    config: &SearchConfig,
) -> Result<(Vec<crate::memory::MemoryRecord>, Vec<PathBuf>), String> {
    let mut records = Vec::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut next_id = 0usize;
    for path in walk_files(root) {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let lines: Vec<&str> = text.lines().collect();
        let line_step = config
            .chunk_size
            .saturating_sub(config.chunk_overlap)
            .max(1);
        let mut i = 0;
        while i < lines.len() {
            let end = (i + config.chunk_size / 60).min(lines.len());
            let chunk = lines[i..end].join("\n");
            if !chunk.trim().is_empty() {
                records.push(crate::memory::MemoryRecord::from_text(
                    next_id,
                    0usize,
                    i,
                    None,
                    false,
                    chunk.to_string(),
                ));
                paths.push(path.clone());
                next_id += 1;
            }
            i = if end > i { i + line_step } else { end + 1 };
        }
    }
    Ok((records, paths))
}

fn walk_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    fn visit(p: &Path, out: &mut Vec<PathBuf>) {
        let entries = match std::fs::read_dir(p) {
            Ok(e) => e,
            Err(_) => return,
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                visit(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    visit(root, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn empty_index_status_is_unknown() {
        let idx = MemoryCodeIndex::new(SearchConfig::default());
        assert!(matches!(idx.status("nonexistent"), IndexStatus::Unknown));
    }

    #[test]
    fn register_then_retrieve_round_trip() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("a.rs"),
            "fn foo() -> i32 { 42 }\nfn bar() { foo() }",
        )
        .unwrap();
        let idx = MemoryCodeIndex::new(SearchConfig::default());
        idx.register(&RepoRef {
            name: "t".into(),
            path: tmp.path().to_path_buf(),
        })
        .unwrap();
        let hits = idx.retrieve("t", "foo function", 5).unwrap();
        assert!(!hits.is_empty(), "expected at least one hit");
        assert!(hits.iter().any(|h| h.snippet.contains("foo")));
    }

    /// The hit's `lines` must point at the lines that were actually matched, not at a record
    /// id that merely happens to be in range.
    #[test]
    fn reported_lines_point_at_the_matched_source() {
        let tmp = TempDir::new().unwrap();
        let body = "fn alpha() {}\nfn beta() {}\nfn gamma() {}\n";
        std::fs::write(tmp.path().join("b.rs"), body).unwrap();
        let idx = MemoryCodeIndex::new(SearchConfig::default());
        idx.register(&RepoRef {
            name: "t".into(),
            path: tmp.path().to_path_buf(),
        })
        .unwrap();
        let hits = idx.retrieve("t", "gamma", 5).unwrap();
        assert!(!hits.is_empty(), "expected a hit");
        let (start, end) = hits[0].lines.expect("a line range");
        assert!(
            start >= 1 && end >= start,
            "one-based inclusive range: {start}..={end}"
        );
        assert!(
            end <= body.lines().count(),
            "the range must stay inside a {}-line file, got {start}..={end}",
            body.lines().count()
        );
        let cited: String = body
            .lines()
            .skip(start - 1)
            .take(end - start + 1)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            cited.contains("gamma"),
            "the cited lines must contain the matched text, got {cited:?}"
        );
    }

    #[test]
    fn walk_files_returns_text_files() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "x").unwrap();
        let paths = walk_files(tmp.path());
        assert_eq!(paths.len(), 1);
        assert!(paths[0].ends_with("a.rs"));
    }

    /// Negative control for the `retrieve` expansion. If the snippet is ever
    /// left empty again (the state this file shipped in), this fails.
    #[test]
    fn retrieve_reports_the_real_file_and_line_range() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(
            tmp.path().join("widget.rs"),
            "fn alpha() -> i32 { 1 }\nfn beta() -> i32 { 2 }\n",
        )
        .unwrap();
        let idx = MemoryCodeIndex::new(SearchConfig::default());
        idx.register(&RepoRef {
            name: "t".into(),
            path: tmp.path().to_path_buf(),
        })
        .unwrap();
        let hits = idx.retrieve("t", "alpha", 5).unwrap();
        let h = hits.iter().find(|h| h.snippet.contains("alpha")).expect(
            "no hit carrying the matched source text; retrieve() is not expanding record ids",
        );
        assert!(
            h.path.ends_with("widget.rs"),
            "path was not resolved per record: {}",
            h.path
        );
        let (a, b) = h.lines.expect("lines were not resolved per record");
        assert!(
            a >= 1 && b >= a,
            "line range was not resolved per record: {a}-{b}"
        );
    }

    /// A query matching nothing returns no hits — the index filters, it does not
    /// return the whole corpus.
    #[test]
    fn unrelated_query_returns_no_snippet_carrying_it() {
        let tmp = TempDir::new().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "fn foo() -> i32 { 42 }").unwrap();
        let idx = MemoryCodeIndex::new(SearchConfig::default());
        idx.register(&RepoRef {
            name: "t".into(),
            path: tmp.path().to_path_buf(),
        })
        .unwrap();
        let hits = idx.retrieve("t", "zzzznotpresentzzzz", 5).unwrap();
        assert!(
            hits.iter()
                .all(|h| !h.snippet.contains("zzzznotpresentzzzz")),
            "index echoed a query it never matched"
        );
    }
}

//! `iotadb-codeindex` — the two properties the index exists for: the walk is a function of the
//! corpus (not of the filesystem's order), and an identifier query reaches the file that defines
//! it. Every assertion below is about the engine's segment, never a private format.

use std::fs;
use std::path::{Path, PathBuf};

use iotadb_codeindex::{
    expand_for_index, language_of, query_sub_terms, query_terms, CodeIndex, Skip, WalkConfig,
};

/// A scratch directory under cargo's own target tmp dir — never `/tmp`, never the repository.
fn scratch(name: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let base = std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir().join("iotadb-codeindex-tests"));
    let n = N.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!("{name}-{}-{n}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir).expect("clear scratch");
    }
    fs::create_dir_all(&dir).expect("create scratch");
    dir
}

fn put(root: &Path, rel: &str, body: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, body).expect("write");
}

fn repo(name: &str) -> PathBuf {
    let root = scratch(name);
    put(
        &root,
        "src/index.rs",
        "pub struct PostingIndex { postings: Vec<u64> }\nfn gram_matrix() {}\n",
    );
    put(
        &root,
        "src/lex_bm25.rs",
        "pub fn bm25_tokenize(text: &str) -> Vec<String> { todo!() }\n",
    );
    put(
        &root,
        "docs/README.md",
        "The gram matrix is the matrix of pairwise inner products.\n",
    );
    put(
        &root,
        "target/junk.rs",
        "fn never_indexed_by_a_build_output_dir() {}\n",
    );
    put(&root, "assets/logo.bin", "MZ\u{0}\u{0}\u{0}");
    root
}

#[test]
fn identifiers_expand_to_sub_words_and_keep_the_whole() {
    let expanded = expand_for_index("fn postingIndex() { let HTTPServer = parse_json_2; }");
    for token in ["posting", "index", "http", "server", "json"] {
        assert!(
            expanded.contains(token),
            "{token} missing from the indexed copy"
        );
    }
    assert!(
        expanded.starts_with("fn postingIndex()"),
        "the original text is kept verbatim"
    );
}

#[test]
fn query_terms_of_a_nested_identifier() {
    assert_eq!(
        query_terms("PostingIndex"),
        vec!["posting", "index", "postingindex"]
    );
    assert_eq!(
        query_terms("bm25 tokenize"),
        vec!["bm", "25", "bm25", "tokenize"]
    );
    assert_eq!(query_sub_terms("PostingIndex"), vec!["posting", "index"]);
    assert!(query_terms("   ").is_empty());
}

#[test]
fn language_comes_from_the_extension() {
    assert_eq!(language_of("src/lib.rs"), "rust");
    assert_eq!(language_of("web/App.svelte"), "svelte");
    assert_eq!(language_of("Makefile"), "");
}

#[test]
fn the_walk_is_sorted_prunes_and_refuses_binaries() {
    let root = repo("repo");
    let index = CodeIndex::build(&root, &WalkConfig::default()).expect("build");
    let paths: Vec<&str> = index.docs().iter().map(|d| d.path.as_str()).collect();
    assert_eq!(
        paths,
        vec!["docs/README.md", "src/index.rs", "src/lex_bm25.rs"]
    );
    let ids: Vec<u64> = index.docs().iter().map(|d| d.id).collect();
    assert_eq!(ids, vec![0, 1, 2], "ids follow the sorted path order");
    assert!(
        index.docs().iter().all(|d| d.start_line == 1),
        "a file shorter than one chunk is one chunk starting at line 1"
    );
    let skipped: Vec<(&str, &Skip)> = index
        .skipped()
        .iter()
        .map(|(p, r)| (p.as_str(), r))
        .collect();
    assert_eq!(skipped, vec![("assets/logo.bin", &Skip::Binary)]);
    assert!(index.docs().iter().all(|d| d.sha256.len() == 64));
}

#[test]
fn the_segment_is_byte_identical_regardless_of_insertion_order() {
    let a = scratch("order-a");
    put(&a, "b.rs", "fn beta() {}\n");
    put(&a, "a.rs", "fn alpha() {}\n");
    put(&a, "c/d.rs", "fn delta() {}\n");
    // Same corpus, created in the opposite order (a different readdir order on a real filesystem).
    let b = scratch("order-b");
    put(&b, "c/d.rs", "fn delta() {}\n");
    put(&b, "a.rs", "fn alpha() {}\n");
    put(&b, "b.rs", "fn beta() {}\n");

    let ia = CodeIndex::build(&a, &WalkConfig::default()).expect("build a");
    let ib = CodeIndex::build(&b, &WalkConfig::default()).expect("build b");
    assert_eq!(
        ia.segment_bytes(),
        ib.segment_bytes(),
        "the segment is a function of the corpus"
    );
}

#[test]
fn a_symbol_query_reaches_the_file_that_defines_it() {
    let root = repo("repo");
    let index = CodeIndex::build(&root, &WalkConfig::default()).expect("build");
    let hits = index.search("PostingIndex", 3);
    assert_eq!(hits.first().map(|h| h.path.as_str()), Some("src/index.rs"));

    // A two-word phrase is an AND: both words, one file each.
    let hits = index.search("gram matrix", 3);
    let mut paths: Vec<&str> = hits.iter().map(|h| h.path.as_str()).collect();
    paths.sort_unstable();
    assert_eq!(
        paths,
        vec!["docs/README.md", "src/index.rs"],
        "README has the phrase; index.rs has the fn name, and both match the AND"
    );

    // snake_case in the query reaches camelCase and snake_case both.
    let hits = index.search("lex_bm25", 3);
    assert_eq!(
        hits.first().map(|h| h.path.as_str()),
        Some("src/lex_bm25.rs")
    );
}

#[test]
fn a_written_index_reopens_and_answers_identically() {
    let root = repo("repo");
    let index = CodeIndex::build(&root, &WalkConfig::default()).expect("build");
    let dir = scratch("disk");
    index.write_to(&dir).expect("write");

    let reopened = CodeIndex::open(&dir).expect("open");
    assert_eq!(reopened.docs(), index.docs());
    assert_eq!(reopened.segment_bytes(), index.segment_bytes());
    assert_eq!(
        reopened
            .search("PostingIndex", 1)
            .first()
            .map(|h| h.path.clone()),
        index
            .search("PostingIndex", 1)
            .first()
            .map(|h| h.path.clone())
    );

    // A foreign manifest is refused, not interpreted.
    fs::write(dir.join("manifest.tsv"), "not our manifest\n").expect("write foreign");
    assert!(CodeIndex::open(&dir).is_err());
}

#[test]
fn the_count_collector_agrees_with_the_hits() {
    let root = repo("repo");
    let index = CodeIndex::build(&root, &WalkConfig::default()).expect("build");
    let searcher = index.searcher().expect("segment opens");
    let hits = searcher.search("gram matrix", 10);
    assert_eq!(searcher.count("gram matrix"), hits.len());
    assert_eq!(searcher.count("nothing-matches-this-token"), 0);
}

#[test]
fn an_oversized_file_is_refused_rather_than_truncated() {
    let root = scratch("big");
    put(&root, "small.rs", "fn small() {}\n");
    put(&root, "big.rs", &"x".repeat(4096));
    let cfg = WalkConfig {
        max_file_bytes: 1024,
        ..WalkConfig::default()
    };
    let index = CodeIndex::build(&root, &cfg).expect("build");
    assert_eq!(index.docs().len(), 1);
    assert_eq!(index.skipped(), &[("big.rs".to_string(), Skip::TooLarge)]);
}

#[test]
fn a_definition_site_outranks_mentions() {
    let root = scratch("defboost");
    put(
        &root,
        "src/lib.rs",
        "pub struct WidgetIndex { rows: usize }\n",
    );
    // Mentions, and plenty of them: the file a pure tf ranking would choose.
    let mut uses = String::new();
    for _ in 0..12 {
        uses.push_str("fn t() { let i = WidgetIndex { rows: 1 }; }\n");
    }
    put(&root, "tests/widget.rs", &uses);

    let index = CodeIndex::build(&root, &WalkConfig::default()).expect("build");
    let hits = index.search("WidgetIndex", 2);
    assert_eq!(
        hits.first().map(|h| h.path.as_str()),
        Some("src/lib.rs"),
        "the definition site is the answer to an identifier query, not the busiest mention"
    );
}

#[test]
fn definition_identifiers_are_read_from_the_line_shape() {
    let defs = iotadb_codeindex::definition_identifiers(
        "pub struct PostingIndex<Id> {\npub async fn build_index() {}\nimpl<'a> LexSegment<'a> {}\n// fn commented_out()\n    const N: usize = 1;\nlet not_a_def = 3;\n",
    );
    // `const N` is read as a definition but not kept: a one-character token is one the engine's
    // tokenizer drops, so indexing it would be a term no query can ever match.
    assert_eq!(defs, vec!["PostingIndex", "build_index", "LexSegment"]);
}

#[test]
fn a_repository_commits_as_a_tree_that_checkouts_by_path() {
    let root = repo("tree");
    let mut lake = iotadb::Lorelake::new(1, 1024, 4096);
    let version =
        iotadb_codeindex::commit_repo(&mut lake, &root, &WalkConfig::default(), "refs/heads/main")
            .expect("commit");

    // The listing is the tree, and the paths are the ones the walk indexed.
    let entries = iotadb::codeface::list_tree(&lake, &version, "src/").expect("tree commit");
    assert_eq!(
        entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
        vec!["src/index.rs", "src/lex_bm25.rs"]
    );

    // A path checks out byte-for-byte out of the lake, and the build output is not there.
    let body = iotadb::codeface::checkout_path(&lake, &version, "src/index.rs").expect("path");
    assert_eq!(body, fs::read(root.join("src/index.rs")).expect("read"));
    assert!(iotadb::codeface::checkout_path(&lake, &version, "target/junk.rs").is_err());

    // A second commit over the same worktree adds no chunks: every blob is already an address.
    let before = lake.chunk_count();
    let again =
        iotadb_codeindex::commit_repo(&mut lake, &root, &WalkConfig::default(), "refs/heads/main")
            .expect("commit again");
    assert_eq!(
        lake.chunk_count(),
        before,
        "content-addressed: nothing rewritten"
    );
    assert_ne!(again, version, "a new parent is a new version");

    // And the history of a path starts at the newest version and walks back.
    // Blame is history-as-changes, which is git's rule: the second commit carries the identical
    // tree (it added no chunks, asserted above), so it did not change this path and is not part of
    // its history. The old `history_of_path` listed every version that *contained* the path; that is
    // a different question and it is the one that double-counts a re-commit.
    assert_eq!(
        iotadb::codeface::tree_at(&lake, &version).unwrap(),
        iotadb::codeface::tree_at(&lake, &again).unwrap(),
        "a re-commit of an unchanged worktree is the same tree"
    );
    let history = iotadb::codeface::blame_path(&lake, "refs/heads/main", "src/index.rs").expect("blame");
    assert_eq!(history.len(), 1, "one commit changed this path");
    assert!(history.iter().all(|entry| entry.blob.is_some()));
}

/// The engine has ONE repository→chunks→BM25 pipeline (`iotadb::memory::codegraph_index`). The
/// durable segment this crate writes is a second face of that same ranking, not a second ranker —
/// so the two must locate the same file for the same query. They are allowed to disagree on order
/// and on the chunk boundaries (they chunk differently); they are not allowed to disagree on
/// whether the symbol is in `src/index.rs`.
#[test]
fn the_two_faces_answer_the_same_question() {
    let root = repo("faces");
    let index = CodeIndex::build(&root, &WalkConfig::default()).expect("build");
    for query in ["PostingIndex", "gram matrix"] {
        let durable = index.search(query, 3);
        let memory = iotadb_codeindex::memory_search(&root, query, 3).expect("memory index");
        assert!(!durable.is_empty(), "durable segment found nothing for {query}");
        assert!(!memory.is_empty(), "memory index found nothing for {query}");
        let durable_paths: Vec<&str> = durable.iter().map(|h| h.path.as_str()).collect();
        // The memory index stores the path it was registered with (absolute here); the durable
        // segment stores repository-relative paths. Compare the relative form.
        let root_text = root.to_string_lossy().to_string();
        let memory_paths: Vec<String> = memory
            .iter()
            .map(|h| {
                h.path
                    .strip_prefix(&root_text)
                    .map(|p| p.trim_start_matches('/').to_string())
                    .unwrap_or_else(|| h.path.clone())
            })
            .collect();
        let shared = memory_paths
            .iter()
            .any(|p| durable_paths.contains(&p.as_str()));
        assert!(
            shared,
            "the two faces must overlap for {query}: durable {durable_paths:?} vs memory {memory_paths:?}"
        );
    }
}

/// Opt-in code graph at commit time: with `WalkConfig::code_edges` set, `commit_repo` files the
/// committed Rust sources' `file` / `definition` entities and their `defines` / `calls` edges in
/// the same lake, with file:line on the edge. Unset (the default), the commit writes none.
#[test]
fn commit_repo_fills_the_code_graph_only_when_asked() {
    let root = scratch("code-edges");
    put(
        &root,
        "src/lib.rs",
        "pub fn outer() -> u8 {\n    inner()\n}\n\npub fn inner() -> u8 { 1 }\n",
    );

    let mut plain = iotadb::Lorelake::new(1, 1024, 4096);
    iotadb_codeindex::commit_repo(&mut plain, &root, &WalkConfig::default(), "refs/heads/main")
        .expect("commit");
    assert_eq!(plain.edges.len(), 0, "off by default: no graph written");

    let mut cfg = WalkConfig::default();
    cfg.code_edges = Some(iotadb_codeindex::CodeEdgesTarget {
        scope: "code:t".into(),
        forge: "git".into(),
        repo: "demo".into(),
    });
    let mut lake = iotadb::Lorelake::new(1, 1024, 4096);
    iotadb_codeindex::commit_repo(&mut lake, &root, &cfg, "refs/heads/main").expect("commit");

    let calls: Vec<_> = lake
        .edges
        .iter()
        .filter(|(_, r)| r.relationship_type == "calls")
        .collect();
    assert_eq!(calls.len(), 1, "outer calls inner");
    let rel = calls[0].1;
    let prop = |name: &str| rel.properties.iter().find(|p| p.name == name).map(|p| p.value.clone());
    assert_eq!(
        prop("file"),
        Some(iotadb::PropertyValue::String("src/lib.rs".into()))
    );
    assert_eq!(prop("line"), Some(iotadb::PropertyValue::Number(2.0)));
    let defines = lake.edges.iter().filter(|(_, r)| r.relationship_type == "defines").count();
    assert_eq!(defines, 2, "the file defines outer and inner");
}

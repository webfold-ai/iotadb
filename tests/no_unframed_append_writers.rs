//! Tripwire for the G13 writers audit: the file-backed append/replay *logs* in `src/` are the
//! `DurableStore` and the event/posting/blob journals (all on `iotadb-log`) plus the memory
//! layer's `.kvlog` files, whose line format is shared with the credential plane. A new
//! `OpenOptions` / `.append(true)` anywhere else under `src/` fails this test until it is converted
//! to `iotadb-log` or added to [`ALLOWED`] with the reason it must stay (lock files, git hooks,
//! test handles and comment text that quote a writer are listed too, because the patterns match
//! the whole line).
//!
//! The checker [`scan`] is pure over `(path, text)` pairs, so it runs on the real tree (must be
//! `Ok`) and on mutants of it — a copy of the tree with a hand-rolled append writer injected —
//! (must be `Err`).

use std::path::{Path, PathBuf};

/// `(path suffix, why a raw `OpenOptions` may stay there)`.
const ALLOWED: &[(&str, &str)] = &[
    (
        "src/workflow/store.rs",
        "DurableStore: the iotadb-log-backed store. Its OpenOptions are the export_kvlog_lines output \
         file (a plain-text dump for `reference-cli db kv`, not a log) and tests that forge a torn tail / a \
         legacy file on purpose.",
    ),
    (
        "src/memory/journal.rs",
        "KvlogJournal: the memory layer's canonical `.kvlog` append-only file (flock, write, \
         sync_data). The kvlog line format is shared with the credential plane (kleis reads the same \
         collections), so it cannot move to iotadb-log's framed format without changing every reader; the \
         remaining OpenOptions in the file are tests and comment text that quote the old writer.",
    ),
    (
        "src/memory/git_history.rs",
        "One OpenOptions appends the `# memoryfold-history:begin` block to a repository's git hook \
         script (idempotent install); the other is a test appending to a temp source file.",
    ),
    (
        "src/memory/auto/rrsi/history.rs",
        "The RRSI edit history (`L_t`): one JSONL record per edit, read back by `records()`. The \
         second OpenOptions is its compaction rewrite (`write(true).truncate(true)`), not an append.",
    ),
    (
        "src/bin/memfold.rs",
        "`append_line`: the `memfold` ingestion CLI's O(1) write path into the memory layer's \
         `<coll>.kvlog`, byte-identical to `Kvlog::set` output; same format constraint as the \
         journal.",
    ),
    (
        "src/blob.rs",
        "A lock file (`refs.lock`), created and held for the single-writer lock; never appended to.",
    ),
    (
        "src/event_log.rs",
        "The event log is on iotadb-log; the OpenOptions here are its lock path and a test handle.",
    ),
    (
        "src/posting_durable.rs",
        "A write-only test handle that forges a damaged posting log; the posting log itself is \
         written through iotadb-log.",
    ),
];

/// Spelled with `concat!` so this file never matches its own patterns if the scan root widens.
const PATTERNS: [&str; 2] = [concat!("Open", "Options"), concat!(".append", "(true)")];

fn rs_files(root: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(root).expect("read src dir") {
        let p = e.expect("dir entry").path();
        if p.is_dir() {
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// Every `(file, pattern)` hit outside [`ALLOWED`]. `Ok` iff there is none.
fn scan(files: &[(String, String)]) -> Result<(), Vec<String>> {
    let mut hits = Vec::new();
    for (path, text) in files {
        if ALLOWED.iter().any(|(suffix, _)| path.ends_with(suffix)) {
            continue;
        }
        for (i, line) in text.lines().enumerate() {
            for pat in PATTERNS {
                if line.contains(pat) {
                    hits.push(format!("{path}:{}: `{pat}`", i + 1));
                }
            }
        }
    }
    if hits.is_empty() {
        Ok(())
    } else {
        Err(hits)
    }
}

fn real_tree() -> Vec<(String, String)> {
    let mut paths = Vec::new();
    rs_files(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut paths,
    );
    assert!(
        paths.len() > 20,
        "the scan must actually see the tree, saw {}",
        paths.len()
    );
    paths
        .into_iter()
        .map(|p| {
            let text = std::fs::read_to_string(&p).expect("read source");
            (p.to_string_lossy().into_owned(), text)
        })
        .collect()
}

#[test]
fn no_unframed_append_writer_exists_outside_the_converted_store() {
    scan(&real_tree()).expect("a raw append writer appeared under src/");
}

#[test]
fn the_scan_sees_the_allowed_store_so_the_allow_list_is_not_vacuous() {
    let tree = real_tree();
    let store = tree
        .iter()
        .find(|(p, _)| p.ends_with("src/workflow/store.rs"))
        .expect("store.rs is scanned");
    assert!(
        PATTERNS.iter().any(|p| store.1.contains(p)),
        "the allow-list entry no longer matches anything"
    );
}

#[test]
fn mutant_tree_with_a_hand_rolled_append_writer_is_caught() {
    let mut tree = real_tree();
    tree.push((
        "src/new_journal.rs".into(),
        format!(
            "fn log(p: &std::path::Path) {{ let _ = std::fs::{}::new(){}.open(p); }}\n",
            PATTERNS[0],
            format_args!(".write(true){}", PATTERNS[1])
        ),
    ));
    let hits = scan(&tree).expect_err("an injected raw append writer must be caught");
    assert!(
        hits.iter().all(|h| h.starts_with("src/new_journal.rs:")),
        "only the injected file: {hits:?}"
    );
    assert_eq!(hits.len(), 2, "both patterns reported: {hits:?}");
}

#[test]
fn mutant_tree_that_moves_the_writer_out_of_the_allowed_file_is_caught() {
    let mut tree = real_tree();
    for (p, _) in &mut tree {
        if p.ends_with("src/workflow/store.rs") {
            *p = "src/workflow/store_renamed.rs".into();
        }
    }
    assert!(
        scan(&tree).is_err(),
        "the allow-list is keyed by path, so a renamed file is not exempt"
    );
}

//! `doctree_eval` — benchmark arm for [`iotadb::memory::doctree`]: build a `DocTree` per document and
//! walk it for each question, emitting one JSON object per question for the agent-evals
//! evaluator to score.
//!
//! ```text
//! doctree_eval <documents.jsonl> <questions.jsonl> [--beam N] [--max-hits N]
//!             [--detector numbered-outline|title-case-outline]
//!             [--trees <trees.jsonl>] [--dump-tree <out.jsonl>]
//! ```
//!
//! **Structure source.** With `--trees <trees.jsonl>` (one line per document,
//! `{"doc_id": "...", "tree": [ ...PageIndex nodes... ]}`) that document's structure is
//! imported by [`iotadb::memory::doctree::DocTree::from_pageindex_json`] instead of being
//! detected — PageIndex's sections, our walk. That is what separates STRUCTURE quality from
//! WALK quality. Documents with no line in that file fall back to the detector path and are
//! counted as `tree_fallbacks` in the stderr summary, so a run can never silently mix the two
//! without saying so.
//!
//! With `--dump-tree <out.jsonl>` every tree this run built FROM DETECTORS is written back as
//! one line `{"doc_id": "...", "tree": [ ... ]}` in `to_pageindex_json` shape — our structure
//! in PageIndex's shape, so the ablation can feed it back through `--trees`. Trees that came
//! in from `--trees` are not dumped back: they are already in that shape, and echoing them
//! would imply we produced them.
//!
//! **Input** (JSONL, one object per line):
//!
//! - documents: `{"doc_id": "...", "pages": ["page 1 text", "page 2 text", ...]}` — `pages[i]`
//!   is page `i + 1`.
//! - questions: `{"qid": "...", "doc_id": "...", "question": "..."}`.
//!
//! Pages are joined with the `<!-- page N -->` markers the doctree input contract expects, so
//! every hit carries a real page range back to the source document.
//!
//! **Output** — one JSON object per line on stdout, in question-file order:
//!
//! ```json
//! {"qid":"q1","doc_id":"d1","hits":[{"page_start":3,"page_end":4,"score":12.39,"title":"..."}],
//!  "nodes_visited":11}
//! ```
//!
//! `retrieve_us` is the wall-clock cost of the *walk only* (the tree was already built and
//! cached when the first question for that document ran). One summary line goes to **stderr**:
//! `doctree_eval docs=N questions=N index_ms_total=… retrieve_us_p50=… retrieve_us_p95=…`.
//!
//! JSON in and out goes through `iotadb::memory::json_compat` / `wirefold::codec::syntax`, never
//! `serde_json`. No network, no model, no vector store.

use wirefold::codec::syntax::{render_surface, Atom, Surface, SyntaxTerm};
use iotadb::memory::doctree::{
    DocTree, HeadingDetector, NumberedOutline, TitleCaseOutline, WalkParams,
};
use iotadb::memory::json_compat::{parse_json, TermExt, Value};
use std::collections::HashMap;
use std::io::Write;
use std::time::Instant;

/// One cached document tree plus the milliseconds it cost to index.
struct Indexed {
    tree: DocTree,
    index_ms: f64,
    /// True when the structure came from `--trees` rather than from a detector.
    from_external_tree: bool,
}

fn main() -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let value = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };

    let (Some(documents_path), Some(questions_path)) = (positional.first(), positional.get(1))
    else {
        eprintln!(
            "usage: doctree_eval <documents.jsonl> <questions.jsonl> [--beam N] [--max-hits N] [--detector NAME]"
        );
        return std::process::ExitCode::from(2);
    };
    let params = WalkParams {
        beam: value("--beam").and_then(|v| v.parse().ok()).unwrap_or(4),
        max_hits: value("--max-hits")
            .and_then(|v| v.parse().ok())
            .unwrap_or(5),
        ..WalkParams::default()
    };
    let force_detector = value("--detector");
    let trees_path = value("--trees");
    let dump_tree_path = value("--dump-tree");

    let mut cache: HashMap<String, Indexed> = HashMap::new();

    // Pass 1: index every document that appears in the questions file (no point building a
    // tree nobody asks about). Index time is charged once per document, before retrieval.
    let questions_text = match std::fs::read_to_string(questions_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("cannot read {questions_path}: {e}");
            return std::process::ExitCode::from(2);
        }
    };
    let mut questions: Vec<(String, String, String)> = Vec::new(); // (qid, doc_id, question)
    for (n, line) in questions_text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = match parse_json::<Value>(line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("skip question line {}: {e}", n + 1);
                continue;
            }
        };
        let (Some(qid), Some(doc_id), Some(question)) = (
            row.get("qid").and_then(Value::as_str),
            row.get("doc_id").and_then(Value::as_str),
            row.get("question").and_then(Value::as_str),
        ) else {
            eprintln!("skip question line {}: missing qid/doc_id/question", n + 1);
            continue;
        };
        questions.push((qid.to_string(), doc_id.to_string(), question.to_string()));
    }

    // External PageIndex trees, keyed by doc_id. Rendered back to JSON text so the library
    // reads exactly what the file said.
    let mut external_trees: HashMap<String, String> = HashMap::new();
    if let Some(path) = &trees_path {
        match std::fs::read_to_string(path) {
            Ok(text) => {
                for (n, line) in text.lines().enumerate() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let row: Value = match parse_json::<Value>(line) {
                        Ok(v) => v,
                        Err(e) => {
                            eprintln!("skip tree line {}: {e}", n + 1);
                            continue;
                        }
                    };
                    let (Some(doc_id), Some(tree)) =
                        (row.get("doc_id").and_then(Value::as_str), row.get("tree"))
                    else {
                        eprintln!("skip tree line {}: missing doc_id/tree", n + 1);
                        continue;
                    };
                    external_trees.insert(doc_id.to_string(), render_surface(tree, Surface::Json));
                }
            }
            Err(e) => {
                eprintln!("cannot read {path}: {e}");
                return std::process::ExitCode::from(2);
            }
        }
    }
    let mut tree_fallbacks = 0usize;

    let documents_text = match std::fs::read_to_string(documents_path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("cannot read {documents_path}: {e}");
            return std::process::ExitCode::from(2);
        }
    };
    for (n, line) in documents_text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let row: Value = match parse_json::<Value>(line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("skip document line {}: {e}", n + 1);
                continue;
            }
        };
        let (Some(doc_id), Some(pages)) = (
            row.get("doc_id").and_then(Value::as_str),
            row.get("pages").and_then(Value::as_array),
        ) else {
            eprintln!("skip document line {}: missing doc_id/pages", n + 1);
            continue;
        };
        let doc_id = doc_id.to_string();
        if !questions.iter().any(|(_, d, _)| *d == doc_id) {
            continue; // unreferenced by any question
        }
        let started = Instant::now();
        let page_texts: Vec<String> = pages
            .iter()
            .map(|p| p.as_str().unwrap_or_default().to_string())
            .collect();
        let text = DocTree::document_from_pages(&page_texts);
        let (tree, from_tree) = build_indexed(
            &text,
            &page_texts,
            external_trees.get(&doc_id),
            force_detector.as_deref(),
        );
        if !from_tree {
            tree_fallbacks += 1;
        }
        cache.insert(
            doc_id.clone(),
            Indexed {
                tree,
                index_ms: started.elapsed().as_secs_f64() * 1000.0,
                from_external_tree: from_tree,
            },
        );
    }

    // Dump what WE built, for the ablation that feeds our structure back in.
    if let Some(path) = &dump_tree_path {
        let file = match std::fs::File::create(path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("cannot write {path}: {e}");
                return std::process::ExitCode::from(2);
            }
        };
        let mut out = std::io::BufWriter::new(file);
        let mut ids: Vec<&String> = cache.keys().collect();
        ids.sort();
        for doc_id in ids {
            let indexed = &cache[doc_id];
            if indexed.from_external_tree {
                continue; // not ours to dump
            }
            let _ = writeln!(
                out,
                "{}",
                render_surface(
                    &SyntaxTerm::Bu(vec![
                        ("doc_id".into(), str_term(doc_id)),
                        ("tree".into(), indexed.tree.to_pageindex_json()),
                    ]),
                    Surface::Json
                )
            );
        }
        let _ = out.flush();
        eprintln!("doctree_eval dumped detector-built trees -> {path}");
    }

    // Pass 2: answer each question against the cached tree. Only the walk is timed.
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let mut retrieve_us: Vec<u128> = Vec::with_capacity(questions.len());
    let mut missing_docs = 0usize;

    for (qid, doc_id, question) in &questions {
        let Some(indexed) = cache.get(doc_id) else {
            missing_docs += 1;
            let hits = SyntaxTerm::Fourth(Vec::new());
            let _ = writeln!(
                out,
                "{}",
                render_surface(
                    &SyntaxTerm::Bu(vec![
                        ("qid".into(), str_term(qid)),
                        ("doc_id".into(), str_term(doc_id)),
                        ("hits".into(), hits),
                        ("nodes_visited".into(), num_term(0)),
                        ("retrieve_us".into(), num_term(0)),
                    ]),
                    Surface::Json
                )
            );
            retrieve_us.push(0);
            continue;
        };
        let started = Instant::now();
        let trace = indexed.tree.search_trace(question, params);
        let elapsed_us = started.elapsed().as_micros();
        retrieve_us.push(elapsed_us);

        let hits = SyntaxTerm::Fourth(
            trace
                .hits
                .iter()
                .map(|hit| {
                    SyntaxTerm::Bu(vec![
                        ("page_start".into(), num_term(hit.page_range.start)),
                        ("page_end".into(), num_term(hit.page_range.end)),
                        ("score".into(), num_term(format!("{:.4}", hit.score))),
                        ("title".into(), str_term(&hit.title)),
                    ])
                })
                .collect(),
        );
        let _ = writeln!(
            out,
            "{}",
            render_surface(
                &SyntaxTerm::Bu(vec![
                    ("qid".into(), str_term(qid)),
                    ("doc_id".into(), str_term(doc_id)),
                    ("hits".into(), hits),
                    ("nodes_visited".into(), num_term(trace.nodes_visited)),
                    ("retrieve_us".into(), num_term(elapsed_us)),
                ]),
                Surface::Json
            )
        );
    }
    let _ = out.flush();

    let index_ms_total: f64 = cache.values().map(|i| i.index_ms).sum();
    let mut sorted = retrieve_us.clone();
    sorted.sort_unstable();
    eprintln!(
        "doctree_eval docs={} questions={} index_ms_total={:.3} retrieve_us_p50={} retrieve_us_p95={} missing_docs={} tree_fallbacks={}",
        cache.len(),
        questions.len(),
        index_ms_total,
        percentile(&sorted, 50),
        percentile(&sorted, 95),
        missing_docs,
        tree_fallbacks
    );
    std::process::ExitCode::SUCCESS
}

/// Build one document's tree, preferring an external PageIndex tree when one was supplied.
///
/// Returns the tree and whether its structure came from `--trees`. A malformed external tree
/// is reported and falls back to the detector path rather than failing the run: a benchmark
/// arm that dies on one bad file measures nothing.
fn build_indexed(
    text: &str,
    pages: &[String],
    external: Option<&String>,
    forced: Option<&str>,
) -> (DocTree, bool) {
    if let Some(tree_json) = external {
        match DocTree::from_pageindex_json(tree_json, pages) {
            Ok(tree) => return (tree, true),
            Err(e) => eprintln!("tree for this doc rejected ({e}); falling back to detectors"),
        }
    }
    (build_tree(text, forced), false)
}

/// Choose the detector that recovers the most structure, then build once with it.
///
/// `NumberedOutline` is tried first because it is the one that recovers real hierarchy from
/// plain PDF text — but it fires on a single stray ALL-CAPS running head ("HELP GUIDE"), and a
/// document whose only heading is one line would collapse into a single section and lose every
/// other heading to the body. So: take whichever detector finds more headings, ties to the
/// numbered one (hierarchy beats flatness).
fn choose_detector(text: &str, forced: Option<&str>) -> &'static str {
    match forced {
        Some("title-case-outline") => "title-case-outline",
        Some("numbered-outline") => "numbered-outline",
        _ => {
            let numbered = NumberedOutline.detect(text).len();
            let title_case = TitleCaseOutline.detect(text).len();
            if title_case > numbered {
                "title-case-outline"
            } else {
                "numbered-outline"
            }
        }
    }
}

/// Build the tree with the chosen detector. `NumberedOutline` runs first; when it recovers no
/// structure (or strictly less than `TitleCaseOutline`), the title-case outline is used instead,
/// which is the shape most text layers carry once numbering has been stripped.
fn build_tree(text: &str, forced: Option<&str>) -> DocTree {
    match choose_detector(text, forced) {
        "title-case-outline" => DocTree::build(text, TitleCaseOutline),
        _ => DocTree::build(text, NumberedOutline),
    }
}

/// Nearest-rank percentile over an already-sorted sample.
fn percentile(sorted: &[u128], p: usize) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (p * sorted.len()).div_ceil(100).max(1);
    sorted[rank.min(sorted.len()) - 1]
}

fn str_term(s: &str) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Str(s.to_string()))
}

fn num_term(n: impl std::fmt::Display) -> SyntaxTerm {
    SyntaxTerm::B(Atom::Num(n.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_joining_emits_one_based_marker_per_page() {
        let joined = DocTree::document_from_pages(&[
            "first page body".to_string(),
            "second page body".to_string(),
        ]);
        assert_eq!(
            joined,
            "<!-- page 1 -->\nfirst page body\n<!-- page 2 -->\nsecond page body\n"
        );
        // The markers are what doctree's PageIndex reads back.
        assert_eq!(
            iotadb::memory::doctree::page_markers(&joined)
                .iter()
                .map(|m| m.page)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn detector_falls_back_to_title_case_when_no_numbering() {
        let numbered = "1. Introduction\nSome body text here.\n1.2 Background\nMore body.\n";
        assert!(!NumberedOutline.detect(numbered).is_empty());
        assert_eq!(
            build_tree(numbered, None).detector_name(),
            "numbered-outline"
        );

        let unnumbered = "About the voice guidance\nThe headset plays a tone when it starts.\n";
        assert!(NumberedOutline.detect(unnumbered).is_empty());
        assert_eq!(
            build_tree(unnumbered, None).detector_name(),
            "title-case-outline"
        );
    }

    /// A single stray ALL-CAPS running head must not collapse the whole document into one
    /// section: the detector that recovers more headings wins.
    #[test]
    fn a_single_caps_heading_does_not_hide_the_title_case_outline() {
        let text = "HELP GUIDE\nWireless Noise Canceling Stereo Headset\n\nAbout the voice guidance\nThe headset plays a tone when it starts.\n\nLocation and function of parts\nTwenty components are listed on page two.\n";
        assert_eq!(
            NumberedOutline.detect(text).len(),
            1,
            "the running head is the only thing numbered-outline finds"
        );
        let tree = build_tree(text, None);
        assert_eq!(tree.detector_name(), "title-case-outline");
        let titles: Vec<&str> = tree.nodes().iter().map(|n| n.title.as_str()).collect();
        assert!(
            titles.contains(&"About the voice guidance"),
            "got {titles:?}"
        );
        assert!(titles.contains(&"Location and function of parts"));
        // An explicit --detector still wins over the heuristic.
        assert_eq!(
            build_tree(text, Some("numbered-outline")).detector_name(),
            "numbered-outline"
        );
    }

    #[test]
    fn percentile_is_nearest_rank() {
        let sorted: Vec<u128> = (1..=10).collect();
        assert_eq!(percentile(&sorted, 50), 5);
        assert_eq!(percentile(&sorted, 95), 10);
        assert_eq!(percentile(&[], 50), 0);
        assert_eq!(percentile(&[7], 50), 7);
    }

    // ── flag handling ─────────────────────────────────────────────────────────────────────────

    fn three_pages() -> Vec<String> {
        vec![
            "Getting started\nInstall the headset and update the firmware.\n".to_string(),
            "Pairing the device\nPair the left cup with your phone.\n".to_string(),
            "Troubleshooting\nReset the headset by holding the power button.\n".to_string(),
        ]
    }

    const EXTERNAL_TREE: &str = r#"[{"title":"Setup","start_index":1,"end_index":2,"summary":"Setup and pairing."},
        {"title":"Troubleshooting","start_index":3,"end_index":3,"summary":"Resetting the headset."}]"#;

    /// `--trees` supplies the structure, so `build_indexed` reports it as external and the
    /// walk sees PageIndex's sections, not ours.
    #[test]
    fn external_tree_is_used_and_reported_as_external() {
        let pages = three_pages();
        let text = DocTree::document_from_pages(&pages);
        let json = EXTERNAL_TREE.to_string();
        let (tree, from_tree) = build_indexed(&text, &pages, Some(&json), None);
        assert!(from_tree, "structure came from --trees");
        assert_eq!(tree.detector_name(), "pageindex-import");
        assert_eq!(tree.len(), 3, "root plus the two imported sections");
        let hits = tree.search(
            "reset the headset",
            iotadb::memory::doctree::WalkParams::default(),
        );
        assert_eq!(
            hits.first().map(|h| h.title.as_str()),
            Some("Troubleshooting")
        );
        assert_eq!(hits.first().map(|h| h.page_range.start), Some(3));
    }

    /// A doc with no line in the trees file takes the detector path and is counted as a
    /// fallback — the summary line must never imply a run is homogeneous when it is not.
    #[test]
    fn a_doc_without_a_tree_falls_back_to_detectors() {
        let pages = three_pages();
        let text = DocTree::document_from_pages(&pages);
        let (tree, from_tree) = build_indexed(&text, &pages, None, None);
        assert!(
            !from_tree,
            "this one came from a detector, so it counts as a fallback"
        );
        assert_ne!(tree.detector_name(), "pageindex-import");
    }

    /// A malformed external tree is reported and falls back rather than killing the run: a
    /// benchmark arm that dies on one bad file measures nothing.
    #[test]
    fn a_malformed_tree_falls_back_instead_of_failing() {
        let pages = three_pages();
        let text = DocTree::document_from_pages(&pages);
        let bad = "{not json".to_string();
        let (tree, from_tree) = build_indexed(&text, &pages, Some(&bad), None);
        assert!(!from_tree, "a rejected tree counts as a fallback");
        assert_ne!(tree.detector_name(), "pageindex-import");
    }

    /// Dumping and replaying our own structure is the ablation path: dump -> --trees must
    /// give the same node count back.
    #[test]
    fn dumped_trees_reimport_to_the_same_node_count() {
        let pages = three_pages();
        let text = DocTree::document_from_pages(&pages);
        let (built, _) = build_indexed(&text, &pages, None, None);
        let dumped = built.to_pageindex_json_string();
        let (replayed, from_tree) = build_indexed(&text, &pages, Some(&dumped), None);
        assert!(from_tree);
        assert_eq!(
            replayed.len(),
            built.len(),
            "node count survives dump -> replay"
        );
        let titles: Vec<&str> = built.nodes().iter().map(|n| n.title.as_str()).collect();
        let replayed_titles: Vec<&str> =
            replayed.nodes().iter().map(|n| n.title.as_str()).collect();
        assert_eq!(replayed_titles, titles);
    }

    /// The JSONL page array and the library's joiner must agree — the arm joins with
    /// `DocTree::document_from_pages` directly, and the detector fallback uses the same
    /// string, so one spelling of the document is all there is.
    #[test]
    fn the_jsonl_pages_join_exactly_as_the_library_joiner_does() {
        let pages = vec![str_term("first page body"), str_term("second page body")];
        let texts: Vec<String> = pages
            .iter()
            .map(|p| p.as_str().unwrap_or_default().to_string())
            .collect();
        assert_eq!(
            DocTree::document_from_pages(&texts),
            "<!-- page 1 -->\nfirst page body\n<!-- page 2 -->\nsecond page body\n"
        );
    }
}

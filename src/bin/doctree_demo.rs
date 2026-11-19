//! `doctree_demo` — build a [`iotadb::memory::doctree`] over a text file and walk it for one query.
//!
//! Usage:
//!
//! ```text
//! doctree_demo <file> <query> [--detector markdown-atx|numbered-outline|title-case-outline]
//!             [--beam N] [--max-hits N] [--print-tree] [--json <out.json>]
//! ```
//!
//! The input is markdown-ish text with optional `<!-- page N -->` markers (what
//! `superdocuments`' `graph.to_markdown` emits). No network, no model, no vector store — the
//! index is BM25 over hashtrinity `Table`s and the summaries are closed-form pyramid views.
//!
//! Exit status: 0 on success (including "no hits"), 2 on bad usage / unreadable file.

use iotadb::memory::doctree::{
    render_tree, DocTree, HeadingDetector, NumberedOutline, TitleCaseOutline, WalkParams,
};
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let positional: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let flag = |name: &str| args.iter().any(|a| a == name);
    let value = |name: &str| {
        args.iter()
            .position(|a| a == name)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };

    let (Some(path), Some(query)) = (positional.first(), positional.get(1)) else {
        eprintln!("usage: doctree_demo <file> <query> [--detector NAME] [--beam N] [--max-hits N] [--print-tree] [--json OUT]");
        return ExitCode::from(2);
    };

    let detector_name = value("--detector").unwrap_or_else(|| "markdown-atx".to_string());
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("cannot read {path}: {e}");
            return ExitCode::from(2);
        }
    };

    let started = std::time::Instant::now();
    let tree: DocTree = match detector_name.as_str() {
        "numbered-outline" | "pdf" => DocTree::build(&text, NumberedOutline),
        "title-case-outline" => DocTree::build(&text, TitleCaseOutline),
        "markdown-atx" | "markdown" | "md" => DocTree::from_markdown(&text),
        other => {
            eprintln!("unknown detector {other}");
            return ExitCode::from(2);
        }
    };
    let build_ms = started.elapsed().as_secs_f64() * 1000.0;

    if flag("--print-tree") {
        print!("{}", render_tree(&tree));
    }

    let params = WalkParams {
        beam: value("--beam").and_then(|v| v.parse().ok()).unwrap_or(4),
        max_hits: value("--max-hits")
            .and_then(|v| v.parse().ok())
            .unwrap_or(5),
        ..WalkParams::default()
    };

    let walk_started = std::time::Instant::now();
    let trace = tree.search_trace(query, params);
    let walk_us = walk_started.elapsed().as_micros();

    println!("file={path}");
    println!(
        "detector={detector_name} (resolved: {})",
        tree.detector_name()
    );
    println!("bytes={} lines={}", text.len(), text.lines().count());
    println!(
        "nodes={} leaves={} max_depth={}",
        tree.len(),
        count_leaves(&tree),
        max_depth(&tree)
    );
    println!("build_ms={build_ms:.3}");
    println!("query={query}");
    println!(
        "nodes_visited={} of {} ({:.1}%) collapsed_hits={} walk_us={walk_us}",
        trace.nodes_visited,
        trace.nodes_total,
        100.0 * trace.nodes_visited as f64 / trace.nodes_total.max(1) as f64,
        trace.collapsed_hits
    );

    for (rank, hit) in trace.hits.iter().enumerate() {
        println!();
        println!(
            "#{} score={:.4} node={} {}",
            rank + 1,
            hit.score,
            hit.node_id,
            hit.title
        );
        println!(
            "   pages {}-{}  bytes {}-{}",
            hit.page_range.start, hit.page_range.end, hit.byte_range.0, hit.byte_range.1
        );
        if !hit.heading_path.is_empty() {
            println!("   path: {}", hit.heading_path.join(" > "));
        }
        println!("   {}", hit.snippet);
    }

    if let Some(out) = value("--json") {
        let json = tree.to_pageindex_json_string();
        if let Err(e) = std::fs::write(&out, json) {
            eprintln!("cannot write {out}: {e}");
            return ExitCode::from(2);
        }
        println!();
        println!("wrote pageindex json -> {out}");
    }

    ExitCode::SUCCESS
}

fn count_leaves(tree: &DocTree) -> usize {
    tree.nodes().iter().filter(|n| n.is_leaf()).count()
}

fn max_depth(tree: &DocTree) -> usize {
    tree.nodes().iter().map(|n| n.depth).max().unwrap_or(0)
}

/// Keeps the `HeadingDetector` trait name referenced so the pluggable-detector contract is
/// visible at the call site (and so a missing import fails loudly here, not silently).
#[allow(dead_code)]
fn detector_name_of<D: HeadingDetector>(d: &D) -> &'static str {
    d.name()
}

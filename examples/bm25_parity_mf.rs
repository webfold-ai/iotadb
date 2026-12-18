//! Ranking dump for memoryfold's two BM25 paths (MemoryStore lexical face, DocTree) over a fixed
//! corpus and query set, used to show that moving the BM25 formula into `iotadb-bm25` changed no
//! ranking. Same corpus rules as `bm25_parity_lex` in the iotaDB root package.
//!
//!   cargo run --release -p memoryfold --example bm25_parity_mf -- <corpus_dir> <queries_file>
//!
//! Output: `store\t<query#>\t<rank>\t<id>\t<lexical_f32_bits_hex>` and
//!         `tree\t<query#>\t<rank>\t<file#>:<node_id>\t<score_f64_bits_hex>`.
use iotadb::memory::doctree::{DocTree, WalkParams};
use iotadb::memory::{FusionModel, MemoryRecord, MemoryStore};

fn files(dir: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![std::path::PathBuf::from(dir)];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).expect("read corpus dir") {
            let p = e.expect("dir entry").path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "md") {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let paths = files(&args[1]);
    let texts: Vec<String> = paths
        .iter()
        .map(|p| std::fs::read_to_string(p).expect("read md"))
        .collect();
    let queries: Vec<String> = std::fs::read_to_string(&args[2])
        .expect("read queries")
        .lines()
        .map(str::to_string)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let mut records = Vec::new();
    let mut n = 0usize;
    for text in &texts {
        for para in text.split("\n\n") {
            let p = para.trim();
            if p.len() >= 40 {
                records.push(MemoryRecord::from_text(n, 0, n, None, false, p));
                n += 1;
            }
        }
    }
    let store = MemoryStore::from_records(records);
    let trees: Vec<DocTree> = texts.iter().map(|t| DocTree::from_markdown(t)).collect();
    eprintln!(
        "mf: {n} store records, {} trees, {} queries",
        trees.len(),
        queries.len()
    );
    let fusion = FusionModel::default();
    for (qi, q) in queries.iter().enumerate() {
        for (rank, h) in store
            .search(
                &iotadb::memory::access::QueryContext::from_launch_env(),
                q,
                0,
                10,
                &fusion,
            )
            .iter()
            .enumerate()
        {
            println!("store\t{qi}\t{rank}\t{}\t{:08x}", h.id, h.lexical.to_bits());
        }
        let mut tree_hits: Vec<(usize, usize, f64)> = Vec::new();
        for (fi, t) in trees.iter().enumerate() {
            for h in t.search(q, WalkParams::default()) {
                tree_hits.push((fi, h.node_id, h.score));
            }
        }
        tree_hits.sort_by(|a, b| b.2.total_cmp(&a.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
        for (rank, (fi, node, s)) in tree_hits.iter().take(10).enumerate() {
            println!("tree\t{qi}\t{rank}\t{fi}:{node}\t{:016x}", s.to_bits());
        }
    }
}

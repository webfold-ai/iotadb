//! Ranking dump for the `lex_bm25` face over a fixed corpus and query set, used to show that moving
//! the BM25 formula into `iotadb-bm25` changed no ranking. Run the same file on the old and the new
//! tree and diff the output.
//!
//!   cargo run --release --example bm25_parity_lex -- <corpus_dir> <queries_file>
//!
//! Corpus: every `*.md` file under `corpus_dir` (sorted by path), split into paragraphs on blank
//! lines; each paragraph is one document, ids in that order. Queries: one per line.
//! Output: `lex\t<query#>\t<rank>\t<doc_id>\t<score_f32_bits_hex>`.
use iotadb::lex_bm25::{Bm25Index, Bm25Searcher, LexBm25Segment, SearchMode, SearchOutput, TopK};

fn corpus(dir: &str) -> Vec<String> {
    let mut files = Vec::new();
    let mut stack = vec![std::path::PathBuf::from(dir)];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).expect("read corpus dir") {
            let p = e.expect("dir entry").path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "md") {
                files.push(p);
            }
        }
    }
    files.sort();
    let mut docs = Vec::new();
    for f in files {
        let text = std::fs::read_to_string(&f).expect("read md");
        for para in text.split("\n\n") {
            let p = para.trim();
            if p.len() >= 40 {
                docs.push(p.to_string());
            }
        }
    }
    docs
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let docs = corpus(&args[1]);
    let queries: Vec<String> = std::fs::read_to_string(&args[2])
        .expect("read queries")
        .lines()
        .map(str::to_string)
        .filter(|l| !l.trim().is_empty())
        .collect();
    let index = Bm25Index::build(docs.iter().enumerate().map(|(i, d)| (i as u64, d.as_str())));
    let bytes = index.segment_bytes();
    let seg = LexBm25Segment::open(&bytes).expect("open segment");
    let searcher = Bm25Searcher::new(vec![seg]);
    eprintln!("lex: {} docs, {} queries", docs.len(), queries.len());
    for (qi, q) in queries.iter().enumerate() {
        let lower = q.to_lowercase();
        let terms: Vec<&str> = lower.split_whitespace().collect();
        if let Ok(SearchOutput::Hits(hits)) =
            searcher.search(&terms, SearchMode::Union, TopK::Hits(10))
        {
            for (rank, (id, s)) in hits.iter().enumerate() {
                println!("lex\t{qi}\t{rank}\t{id}\t{:08x}", s.to_bits());
            }
        }
    }
}

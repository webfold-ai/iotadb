//! `codeindex` — build and query a repository index.
//!
//! ```text
//! codeindex build <repo> [-o <dir>] [--max-bytes N] [--max-files N]
//! codeindex search <dir> <query...> [-k N] [--json]
//! codeindex stats <dir>
//! codeindex bench <dir> <queries-file> [-k N] [--reps N]
//! ```
//!
//! `build` writes `<dir>/{segment.lxs3,manifest.tsv}`; every other command reads only those two
//! files, so a query costs no walk.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use iotadb_codeindex::{CodeIndex, Skip, WalkConfig};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("build") => build(&args[1..]),
        Some("search") => search(&args[1..]),
        Some("stats") => stats(&args[1..]),
        Some("bench") => bench(&args[1..]),
        Some("lake") => lake(&args[1..]),
        _ => {
            eprintln!(
                "usage:\n  codeindex build <repo> [-o <dir>] [--max-bytes N] [--max-files N]\n  codeindex search <dir> <query...> [-k N] [--json]\n  codeindex stats <dir>\n  codeindex bench <dir> <queries-file> [-k N] [--reps N]"
            );
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("codeindex: {e}");
            ExitCode::FAILURE
        }
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.get(i + 1).cloned()
}

fn build(args: &[String]) -> Result<(), String> {
    let root = PathBuf::from(args.first().ok_or("build needs a repository root")?);
    let out = flag(args, "-o").map_or_else(|| root.join(".codeindex"), PathBuf::from);
    let mut cfg = WalkConfig::default();
    if let Some(v) = flag(args, "--max-bytes") {
        cfg.max_file_bytes = v.parse().map_err(|_| "--max-bytes must be an integer")?;
    }
    if let Some(v) = flag(args, "--max-files") {
        cfg.max_files = v.parse().map_err(|_| "--max-files must be an integer")?;
    }
    if let Some(v) = flag(args, "--chunk-lines") {
        cfg.chunk_lines = v.parse().map_err(|_| "--chunk-lines must be an integer")?;
    }
    if let Some(v) = flag(args, "--chunk-overlap") {
        cfg.chunk_overlap = v
            .parse()
            .map_err(|_| "--chunk-overlap must be an integer")?;
    }
    let started = Instant::now();
    let index =
        CodeIndex::build(&root, &cfg).map_err(|e| format!("walk {}: {e}", root.display()))?;
    let walk_ms = started.elapsed().as_millis();
    index
        .write_to(&out)
        .map_err(|e| format!("write {}: {e}", out.display()))?;

    let seg = index.segment_bytes().len();
    let docs = index.docs().len();
    let read: u64 = index.docs().iter().map(|d| d.bytes).sum();
    let mut by_skip = std::collections::BTreeMap::new();
    for (_, reason) in index.skipped() {
        let key = match reason {
            Skip::TooLarge => "too-large",
            Skip::Binary => "binary",
            Skip::Unreadable(_) => "unreadable",
            Skip::Budget => "budget",
        };
        *by_skip.entry(key).or_insert(0usize) += 1;
    }
    println!(
        "docs {}  read {}  skipped {}  segment {}  files/dir 2  walk+index {} ms → {}",
        docs,
        human(read),
        index.skipped().len(),
        human(seg as u64),
        walk_ms,
        out.display()
    );
    if !by_skip.is_empty() {
        let summary: Vec<String> = by_skip.iter().map(|(k, v)| format!("{k}={v}")).collect();
        println!("skipped: {}", summary.join(" "));
    }
    let mut langs = std::collections::BTreeMap::new();
    for d in index.docs() {
        *langs.entry(d.lang.clone()).or_insert(0usize) += 1;
    }
    let mut langs: Vec<(String, usize)> = langs.into_iter().collect();
    langs.sort_by(|a, b| b.1.cmp(&a.1));
    println!(
        "langs: {}",
        langs
            .iter()
            .take(10)
            .map(|(l, n)| format!("{}({n})", if l.is_empty() { "unknown" } else { l }))
            .collect::<Vec<_>>()
            .join(" ")
    );
    Ok(())
}

fn open(dir: &str) -> Result<CodeIndex, String> {
    CodeIndex::open(Path::new(dir)).map_err(|e| format!("open {dir}: {e}"))
}

fn search(args: &[String]) -> Result<(), String> {
    let dir = args.first().ok_or("search needs an index directory")?;
    let json = args.iter().any(|a| a == "--json");
    let k: usize = flag(args, "-k")
        .map(|v| v.parse().map_err(|_| "-k must be an integer"))
        .transpose()?
        .unwrap_or(10);
    let query = args[1..]
        .iter()
        .take_while(|a| !a.starts_with('-'))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    if query.trim().is_empty() {
        return Err("search needs a query".into());
    }
    let index = open(dir)?;
    let started = Instant::now();
    let hits = index.search(&query, k);
    let elapsed = started.elapsed();
    if json {
        let rows: Vec<String> = hits
            .iter()
            .map(|h| {
                format!(
                    "{{\"id\":{},\"path\":\"{}\",\"lang\":\"{}\",\"score\":{:.4},\"start\":{},\"end\":{}}}",
                    h.id, h.path, h.lang, h.score, h.start_line, h.end_line
                )
            })
            .collect();
        println!(
            "{{\"query\":\"{}\",\"us\":{},\"hits\":[{}]}}",
            query,
            elapsed.as_micros(),
            rows.join(",")
        );
    } else {
        println!(
            "{} hit(s) in {} µs for '{}'",
            hits.len(),
            elapsed.as_micros(),
            query
        );
        for h in &hits {
            println!(
                "{:>8.3}  {:9}  {}:{}-{}",
                h.score, h.lang, h.path, h.start_line, h.end_line
            );
        }
    }
    Ok(())
}

fn stats(args: &[String]) -> Result<(), String> {
    let dir = args.first().ok_or("stats needs an index directory")?;
    let index = open(dir)?;
    let seg = index.segment_bytes().len();
    let bytes: u64 = index.docs().iter().map(|d| d.bytes).sum();
    println!("docs      {}", index.docs().len());
    println!("source    {}", human(bytes));
    println!(
        "segment   {} ({:.1}% of source)",
        human(seg as u64),
        100.0 * seg as f64 / bytes.max(1) as f64
    );
    println!("manifest  {}", index.docs().len());
    Ok(())
}

fn bench(args: &[String]) -> Result<(), String> {
    let dir = args.first().ok_or("bench needs an index directory")?;
    let queries = args
        .get(1)
        .ok_or("bench needs a queries file (one query per line)")?;
    let k: usize = flag(args, "-k")
        .map(|v| v.parse().unwrap_or(10))
        .unwrap_or(10);
    let reps: usize = flag(args, "--reps")
        .map(|v| v.parse().unwrap_or(200))
        .unwrap_or(200);
    let text = std::fs::read_to_string(queries).map_err(|e| format!("read {queries}: {e}"))?;
    let list: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    if list.is_empty() {
        return Err("no queries in file".into());
    }
    let index = open(dir)?;
    let searcher = index.searcher().ok_or("segment does not open")?;
    // Warm: the first call touches every page the query needs.
    for q in &list {
        let _ = searcher.search(q, k);
    }
    let mut micros: Vec<u128> = Vec::with_capacity(list.len() * reps);
    let mut hits = 0usize;
    for _ in 0..reps {
        for q in &list {
            let t = Instant::now();
            hits += searcher.search(q, k).len();
            micros.push(t.elapsed().as_micros());
        }
    }
    micros.sort_unstable();
    let pick = |p: f64| -> u128 {
        let i = ((micros.len() as f64 - 1.0) * p).round() as usize;
        micros[i]
    };
    println!(
        "queries {}  reps {}  k {}  hits/query {:.1}",
        list.len(),
        reps,
        k,
        hits as f64 / (list.len() * reps) as f64
    );
    println!(
        "segment-open+query  p50 {} µs  p90 {} µs  p99 {} µs  max {} µs",
        pick(0.50),
        pick(0.90),
        pick(0.99),
        micros[micros.len() - 1]
    );
    Ok(())
}

/// `codeindex lake <repo> [queries-file]` — commit a worktree into an in-memory lake as ONE tree
/// commit with its lexical segment in the TOC, then answer substring queries from that segment the
/// way the `/search` route does: no rebuild, no cache, no `std` map.
fn lake(args: &[String]) -> Result<(), String> {
    let root = PathBuf::from(args.first().ok_or("lake needs a repository root")?);
    let started = Instant::now();
    let mut lake = iotadb::Lorelake::new(1, 4096, 16384);
    let version = iotadb_codeindex::commit_repo(&mut lake, &root, &WalkConfig::default(), "refs/heads/main")
        .map_err(|e| format!("commit: {e}"))?;
    let commit_ms = started.elapsed().as_millis();
    let tree = iotadb::codeface::tree_at(&lake, &version).map_err(|e| e.to_string())?;
    let seg = lake
        .get_version(&version)
        .and_then(|v| v.segments(iotadb::IndexKind::Lex).first().map(|(_, s)| s.clone()))
        .ok_or("no lexical segment in the TOC")?;
    let mut buf = Vec::new();
    if !lake.read_chunk_into(&seg.hash, &mut buf) {
        return Err("segment chunk missing".into());
    }
    let index = iotadb::PostingIndex::<u64>::from_segment(&buf).ok_or("segment does not reopen")?;
    println!(
        "files {}  chunks {}  segment {} ({})  commit {} ms",
        tree.entries().len(),
        lake.chunk_count(),
        human(seg.len as u64),
        format!(
            "{:.1}% of source",
            100.0 * seg.len as f64
                // The entry no longer carries its length (the manifest is a `SyntaxTerm` of
                // path/blob/mode), so `stats` reads the blobs it is reporting on. This is a
                // reporting command, not a hot path.
                / tree
                    .entries()
                    .iter()
                    .map(|e| iotadb::codeface::read_blob(&lake, &e.blob).map_or(0, |b| b.len()) as f64)
                    .sum::<f64>()
                    .max(1.0)
        ),
        commit_ms
    );
    let queries: Vec<String> = match args.get(1) {
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| format!("read {path}: {e}"))?
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_string)
            .collect(),
        None => vec!["PostingIndex".into(), "gram".into(), "mrl".into()],
    };
    let mut micros: Vec<u128> = Vec::new();
    for q in &queries {
        let t = Instant::now();
        let terms: Vec<String> = q
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|t| !t.is_empty())
            .map(|t| t.to_lowercase())
            .collect();
        let ids = terms.first().map(|t| index.search_prefix(t)).unwrap_or_default();
        let verified = ids
            .iter()
            .filter_map(|id| tree.entries().get(*id as usize))
            .filter(|e| {
                let mut body = Vec::new();
                lake.read_chunk_into(&e.blob, &mut body);
                let lower = String::from_utf8_lossy(&body).to_lowercase();
                terms.iter().all(|t| lower.contains(t.as_str()))
            })
            .count();
        micros.push(t.elapsed().as_micros());
        println!("{:>6} µs  candidates {:>5}  verified {:>4}  {q}", micros[micros.len() - 1], ids.len(), verified);
    }
    micros.sort_unstable();
    if !micros.is_empty() {
        println!("segment search p50 {} µs  max {} µs", micros[micros.len() / 2], micros[micros.len() - 1]);
    }
    Ok(())
}

fn human(n: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < U.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

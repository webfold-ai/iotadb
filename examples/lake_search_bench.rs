//! # `lake_search_bench` — the sharded-lake search measurement for the term-directory change
//!
//! Measures `/lake/search`'s engine — [`iotadb::corpus_ingest::search_sharded_lake_measured`] —
//! on ONE corpus, with and without the term directories, and reports the numbers a before/after
//! claim needs:
//!
//! 1. **ingest** a deterministic synthetic corpus of `--docs N` documents into `--shards K`
//!    shard refs at `--batch` documents per commit round (the deployment runs 8 shards and
//!    ~1,076 docs per segment, so `--batch 8608` reproduces that shape at any scale), sealed to
//!    `--dir`;
//! 2. **scan** — reopen the sealed lake from disk (backed, not resident) and run every `--query`
//!    through the search, recording wall time, `SearchMemoryStats` (segment reads and bytes,
//!    fallback reason) and the process's own read bytes from `/proc/self/io`;
//! 3. **build** — one `build_shard_term_directory` pass per shard ref (this is the pass that
//!    reads every segment once), then seal; the manifests file is scanned for its TOC kinds, so
//!    the `d:` entries are shown to exist on disk, not just in memory;
//! 4. **addressed** — reopen again and re-run the SAME queries; every one must report
//!    `addressed = true` and return EXACTLY the hits the scan returned (the directory is an
//!    acceleration, never a source of truth).
//!
//! The binary uses only the library's public faces — the same functions the server and the
//! offline CLI call — so its numbers are the system's numbers, not a private reimplementation.
//!
//! Example:
//! ```sh
//! cargo run --release --example lake_search_bench -- --docs 500000 --dir .box/lake500k \
//!     --batch 8608 --shards 8 --queries cyclone,climate,zzzznotaword
//! ```

use std::path::Path;
use std::time::Instant;

use iotadb::corpus_ingest::{
    build_shard_posting_pack, build_shard_term_directory, search_sharded_lake_measured, term_dir_ref,
    validate_lake_dir, IngestConfig, RawRecord, SearchMemoryStats, StreamingIngester,
};

/// Deterministic per-run state: a plain LCG, so a corpus is byte-identical across runs and
/// boxes without pulling a rng dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        self.0 >> 11
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// ~24k synthetic words; index i's "rank" is scrambled so zipf sampling spreads over the list.
fn word(i: usize) -> String {
    format!("w{}", (i.wrapping_mul(2654435761)) % 24000)
}

/// Zipf-ish: a word slot drawn from a heavy head and a long tail, so document frequencies span
/// several orders of magnitude the way a crawled corpus's do.
fn zipf_word(rng: &mut Rng) -> String {
    let slot = if rng.next() % 100 < 40 {
        rng.below(200)
    } else if rng.next() % 100 < 60 {
        200 + rng.below(2_000)
    } else {
        2_200 + rng.below(21_800)
    };
    word(slot)
}

/// One synthetic document: HTML shell (the ingested corpus's shape), `words` body words, and the
/// marker terms injected at their target rates. `doc` keys both the URL and the RNG stream, so
/// the corpus is a pure function of `--docs`.
fn make_doc(doc: usize, rng: &mut Rng) -> RawRecord {
    let mut body = String::with_capacity(2_600);
    let sentences = 12 + rng.below(10);
    for _ in 0..sentences {
        for _ in 0..(18 + rng.below(14)) {
            body.push_str(&zipf_word(rng));
            body.push(' ');
        }
    }
    // Marker terms at controlled document frequencies, on top of the base vocabulary.
    if doc % 66 == 0 {
        body.push_str("cyclone cyclone warning ");
    }
    if doc % 12 == 0 {
        body.push_str("climate climate policy ");
    }
    // Rare with a FIXED document count: koala lives only in the first 40k docs, so its df and
    // its segment count stay constant as the corpus grows — the curve branch that shows whether
    // the addressed read volume is flat or grows with the corpus.
    if doc % 1999 == 0 && doc < 40_000 {
        body.push_str("koala habitat survey ");
    }
    // ~2.4 KB of text per document mirrors the deployment's index-bytes-per-document ratio
    // (14.67 GB of Lex segments over 6,077,343 documents). Pad deterministically if short.
    while body.len() < 2_400 {
        body.push_str(&zipf_word(rng));
        body.push(' ');
    }
    let host = doc / 17; // ~1 unique host per 17 documents, like the deployment's domain spread
    RawRecord {
        url: format!("https://host{host}.example.au/docs/page-{doc}.html"),
        warc_record_id: format!("urn:uuid:bench-{doc}"),
        warc_date: "2026-12-07T00:00:00Z".to_string(),
        html_or_text: format!(
            "<html><head><title>bench page {doc}</title></head><body><p>{body}</p></body></html>"
        ),
        is_html: true,
        title: None,
    }
}

fn now_ns() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// The process's own cumulative read bytes (`/proc/self/io`), the OS-level counterpart to
/// `SearchMemoryStats`'s algorithmic byte counts.
fn proc_read_bytes() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|text| {
            text.lines().find(|l| l.starts_with("read_bytes:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or(0)
}

/// Count TOC kind markers in the sealed `manifests` file — the on-disk proof that `d:` entries
/// exist (or don't). A kind marker is the first character of a TOC entry, and TOC entries only
/// ever follow a tab (fifth field, entry one) or a comma (later entries), so these byte patterns
/// cannot match a hash or a number.
fn manifest_toc_kinds(dir: &Path) -> (u64, u64, u64) {
    let bytes = std::fs::read(dir.join("manifests")).unwrap_or_default();
    let count = |needle: &[u8]| -> u64 {
        let mut n = 0u64;
        if needle.len() <= bytes.len() {
            for i in 0..=bytes.len() - needle.len() {
                if &bytes[i..i + needle.len()] == needle {
                    n += 1;
                }
            }
        }
        n
    };
    let lex = count(b",l:") + count(b"\t[l:") + count(b"\tl:");
    let dir_entries = count(b",d:") + count(b"\t[d:") + count(b"\td:");
    let pack_entries = count(b",p:") + count(b"\t[p:") + count(b"\tp:");
    (lex, dir_entries, pack_entries)
}

/// Evict the corpus's own page-cache pages (`POSIX_FADV_DONTNEED`), the standard unprivileged
/// cold-cache technique: the measured phase then reads its data from disk, while binary and
/// library pages stay warm — cold-DATA, not cold-machine. Returns the bytes evicted.
#[cfg(target_os = "linux")]
fn evict_corpus_pages(dir: &Path) -> u64 {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }
    fn walk(path: &Path, evicted: &mut u64) {
        let Ok(entries) = std::fs::read_dir(path) else { return };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, evicted);
            } else if let Ok(f) = std::fs::File::open(&p) {
                let len = f.metadata().map(|m| m.len()).unwrap_or(0);
                // 4 = POSIX_FADV_DONTNEED.
                unsafe { posix_fadvise(f.as_raw_fd(), 0, 0, 4) };
                *evicted += len;
            }
        }
    }
    let mut evicted = 0u64;
    walk(dir, &mut evicted);
    evicted
}

struct QueryResult {
    query: String,
    wall_ms: u128,
    hits: Vec<iotadb::corpus_ingest::ShardedSearchResult>,
    stats: SearchMemoryStats,
    proc_bytes: u64,
}

fn run_queries(
    lake: &iotadb::Lorelake,
    queries: &[String],
    phase: &str,
    cold: bool,
    dir: &Path,
) -> Vec<QueryResult> {
    let mut out = Vec::new();
    for q in queries {
        if cold {
            let evicted = evict_corpus_pages(dir);
            println!("{}", serde_json::json!({"phase": "evict", "query": q, "evicted_bytes": evicted}));
        }
        let before = proc_read_bytes();
        let t0 = Instant::now();
        let mut stats = SearchMemoryStats::default();
        let hits = search_sharded_lake_measured(lake, "crawl_shard", q, 10, None, &mut stats)
            .expect("search");
        let wall = t0.elapsed().as_millis();
        let proc_delta = proc_read_bytes().saturating_sub(before);
        let top = hits.first().map(|h| h.canonical_url.clone());
        println!(
            "{}",
            serde_json::json!({
                "phase": phase, "query": q, "wall_ms": wall, "hits": hits.len(), "top_url": top,
                "cold": cold,
                "top_scores": hits.iter().take(5).map(|h| h.score).collect::<Vec<_>>(),
                "addressed": stats.addressed, "fallback_reason": stats.fallback_reason,
                "segment_reads": stats.segment_reads, "segment_bytes_read": stats.segment_bytes_read,
                "directory_chunk_reads": stats.directory_chunk_reads,
                "directory_bytes_read": stats.directory_bytes_read,
                "pack": stats.pack, "pack_fallback_reason": stats.pack_fallback_reason,
                "pack_chunk_reads": stats.pack_chunk_reads, "pack_range_reads": stats.pack_range_reads,
                "pack_bytes_read": stats.pack_bytes_read,
                "scoring_micros": stats.scoring_micros, "metadata_micros": stats.metadata_micros,
                "metadata_chunk_reads": stats.metadata_chunk_reads,
                "proc_read_bytes": proc_delta,
                "top_score": hits.first().map(|h| h.score),
            })
        );
        out.push(QueryResult { query: q.clone(), wall_ms: wall, hits, stats, proc_bytes: proc_delta });
    }
    out
}

/// Print the corpus statistics both paths feed the scorer, side by side: what a full walk's
/// `observe` accumulates, and what the term directory carries. Any field that differs explains a
/// score difference between the paths; the parity assertion needs ALL of them equal.
fn dump_corpus_stats(lake: &iotadb::Lorelake, queries: &[String]) {
    use iotadb::lex_bm25::{Bm25CorpusStats, LexBm25Segment};
    let mut observe_stats = Bm25CorpusStats::default();
    let mut segments_seen = 0usize;
    for ref_name in lake.list_refs().into_iter().filter(|r| r.starts_with("crawl_shard")) {
        let Some(head) = lake.resolve_ref(&ref_name) else { continue };
        let mut curr = Some(head);
        let mut visited = std::collections::HashSet::new();
        while let Some(vh) = curr {
            if !visited.insert(vh.clone()) {
                break;
            }
            let Some(version) = lake.get_version(&vh) else { break };
            for seg in &version.toc {
                if seg.kind == iotadb::IndexKind::Lex {
                    let mut bytes = Vec::new();
                    if !lake.read_chunk_into(&seg.hash, &mut bytes) {
                        continue;
                    }
                    if let Some(segment) = LexBm25Segment::open(&bytes) {
                        let term_refs: Vec<&str> = queries.iter().map(|s| s.as_str()).collect();
                        observe_stats.observe(&segment, &term_refs);
                        segments_seen += 1;
                    }
                }
            }
            curr = version.parents.first().cloned();
        }
    }
    println!(
        "{}",
        serde_json::json!({
            "phase": "diag-observe", "segments": segments_seen,
            "n_docs": observe_stats.totals().0, "total_tokens": observe_stats.totals().1,
            "df": queries.iter().map(|q| serde_json::json!({"term": q, "df": observe_stats.df_of(q)})).collect::<Vec<_>>(),
        })
    );
    // The directory's numbers, straight from the top chunks.
    let mut dir_n_docs = 0u64;
    let mut dir_total_tokens = 0u64;
    let mut dir_df: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    let mut dir_segments = 0usize;
    for ref_name in lake.list_refs().into_iter().filter(|r| r.starts_with("crawl_shard")) {
        let Some(dir_head) = lake.resolve_ref(&term_dir_ref(&ref_name)) else { continue };
        let Some(version) = lake.get_version(&dir_head) else { continue };
        let Some(top) = version.toc.iter().find(|s| s.kind == iotadb::IndexKind::TermDir) else { continue };
        let mut bytes = Vec::new();
        if !lake.read_chunk_into(&top.hash, &mut bytes) {
            continue;
        }
        let Some(directory) = iotadb::term_dir::TermDirectory::from_bytes(&bytes) else { continue };
        dir_n_docs += directory.n_docs;
        dir_total_tokens += directory.total_tokens;
        dir_segments += directory.segments.len();
        for q in queries {
            let key = iotadb::term_dir::term_key(q);
            let bucket_ordinal = directory.bucket_of(&key);
            let Some(bucket_hash) = directory.buckets.get(bucket_ordinal) else { continue };
            let Some(top_bucket) = version.toc.iter().filter(|s| s.kind == iotadb::IndexKind::TermDir).nth(1 + bucket_ordinal) else { continue };
            let mut bucket_bytes = Vec::new();
            if !lake.read_chunk_into(&top_bucket.hash, &mut bucket_bytes) {
                continue;
            }
            if let Some((df, ordinals)) = directory.lookup(&bucket_bytes, &key) {
                *dir_df.entry(q.clone()).or_insert(0u64) += df;
                let _ = ordinals;
            }
        }
    }
    println!(
        "{}",
        serde_json::json!({
            "phase": "diag-directory", "segments": dir_segments,
            "n_docs": dir_n_docs, "total_tokens": dir_total_tokens, "df": dir_df,
        })
    );
}

fn main() {
    let mut docs = 250_000usize;
    let mut batch = 8_608usize;
    let mut shards = 8usize;
    let mut dir = std::path::PathBuf::from(".box/lake-bench");
    let mut queries: Vec<String> = vec!["cyclone".into(), "climate".into(), "koala".into(), "zzzznotaword".into()];
    let mut diag_only = false;
    let mut print_hits = false;
    let mut cold = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--docs" => docs = args.next().unwrap().parse().unwrap(),
            "--batch" => batch = args.next().unwrap().parse().unwrap(),
            "--shards" => shards = args.next().unwrap().parse().unwrap(),
            "--dir" => dir = args.next().unwrap().into(),
            "--queries" => {
                queries = args.next().unwrap().split(',').map(str::to_string).collect();
            }
            "--diag-only" => diag_only = true,
            "--print-hits" => print_hits = true,
            "--cold" => cold = true,
            other => panic!("unknown arg {other}"),
        }
    }

    // ── 1. ingest (skipped when the sealed lake already exists) ─────────────────────────────
    if diag_only || print_hits {
        let lake = validate_lake_dir(&dir).expect("reopen");
        if diag_only {
            dump_corpus_stats(&lake, &queries);
        } else {
            let mut stats = SearchMemoryStats::default();
            for q in &queries {
                let hits = search_sharded_lake_measured(&lake, "crawl_shard", q, 10, None, &mut stats)
                    .expect("search");
                println!(
                    "{}",
                    serde_json::json!({
                        "query": q, "addressed": stats.addressed,
                        "fallback_reason": stats.fallback_reason,
                        "hits": hits,
                    })
                );
            }
        }
        return;
    }
    if !dir.join("manifests").exists() {
        let t0 = Instant::now();
        let config = IngestConfig {
            tld: Some(".au".to_string()),
            host_allowlist: None,
            n_shards: shards,
            shard_prefix: "crawl_shard".to_string(),
        };
        let mut ingester = StreamingIngester::new(config, batch, None, None);
        for doc in 0..docs {
            let mut rng = Rng(0x9E3779B97F4A7C15 ^ (doc as u64).wrapping_mul(0xFF51AFD7));
            if !ingester.process_record(make_doc(doc, &mut rng)) {
                break;
            }
        }
        let corpus = ingester.finish();
        let report = iotadb::seal_to_dir(&corpus.lake, &dir).expect("seal");
        println!(
            "{}",
            serde_json::json!({
                "phase": "ingest", "docs": docs, "shards": shards, "batch": batch,
                "docs_seen": corpus.stats.docs_seen, "docs_indexed": corpus.stats.docs_indexed,
                "docs_simhash_deduped": corpus.stats.docs_simhash_deduped,
                "lxs3_bytes": corpus.stats.lxs3_bytes,
                "metadata_bytes": corpus.stats.metadata_bytes,
                "chunks_written": report.chunks_written, "bytes_written": report.bytes_written,
                "ingest_ms": t0.elapsed().as_millis(),
            })
        );
    }

    // ── 2. scan: no term directory exists yet ──────────────────────────────────────────────
    let lake = validate_lake_dir(&dir).expect("reopen");
    println!(
        "{}",
        serde_json::json!({"phase": "reopen-scan", "refs": lake.list_refs().len()})
    );
    let scan_results = run_queries(&lake, &queries, "scan", cold, &dir);
    drop(lake);

    // ── 3. build the term directories: the one pass that reads every segment ───────────────
    let t0 = Instant::now();
    if cold {
        let evicted = evict_corpus_pages(&dir);
        println!("{}", serde_json::json!({"phase": "evict", "query": "(build)", "evicted_bytes": evicted}));
    }
    {
        let mut lake = validate_lake_dir(&dir).expect("reopen for build");
        let shard_refs: Vec<String> = lake
            .list_refs()
            .into_iter()
            .filter(|r| r.starts_with("crawl_shard"))
            .collect();
        for shard in &shard_refs {
            let t1 = Instant::now();
            let built = build_shard_term_directory(&mut lake, shard).expect("build termdir");
            println!(
                "{}",
                serde_json::json!({
                    "phase": "build", "shard": shard, "segments": built.segments.len(),
                    "buckets": built.bucket_count, "n_docs": built.n_docs,
                    "ms": t1.elapsed().as_millis(),
                })
            );
        }
        iotadb::seal_to_dir(&lake, &dir).expect("seal termdir");
    }
    println!(
        "{}",
        serde_json::json!({"phase": "build-total", "ms": t0.elapsed().as_millis()})
    );
    let (lex_kinds, dir_kinds, _pack_kinds_before) = manifest_toc_kinds(&dir);
    println!(
        "{}",
        serde_json::json!({"phase": "manifest-toc", "lex_entries": lex_kinds, "termdir_entries": dir_kinds})
    );

    // ── 4. addressed: same lake from disk, same queries ────────────────────────────────────
    let lake = validate_lake_dir(&dir).expect("reopen addressed");
    let addressed_results = run_queries(&lake, &queries, "addressed", cold, &dir);
    let health = iotadb::corpus_ingest::term_directory_health(&lake, "crawl_shard");
    println!(
        "{}",
        serde_json::json!({
            "phase": "health",
            "shards": health.len(),
            "with_directory": health.iter().filter(|s| s.directory_present).count(),
            "bound_to_current_head": health.iter().filter(|s| s.bound_to_current_head).count(),
        })
    );

    // ── parity: the addressed path must return exactly what the scan returned ───────────────
    for (scan, addressed) in scan_results.iter().zip(addressed_results.iter()) {
        assert_eq!(scan.query, addressed.query);
        assert_eq!(
            scan.hits, addressed.hits,
            "query `{}`: the addressed path must answer exactly what the scan answers (same hits, same scores, same order)",
            scan.query
        );
        assert!(
            addressed.stats.addressed,
            "query `{}`: expected the term directory to be used",
            scan.query
        );
        assert!(
            addressed.stats.segment_bytes_read <= scan.stats.segment_bytes_read,
            "query `{}`: the addressed path read more segment bytes than the scan",
            scan.query
        );
    }
    // The corpus statistics the two paths scored with must agree field for field; the hit
    // equality above already implies it, and the diag lines make any drift visible.
    // ── 5. build the contiguous posting packs: one byte range per term per shard ───────────
    let tmp = dir.join(".postpack-tmp");
    let t0 = Instant::now();
    if cold {
        let evicted = evict_corpus_pages(&dir);
        println!("{}", serde_json::json!({"phase": "evict", "query": "(pack-build)", "evicted_bytes": evicted}));
    }
    {
        let mut lake = validate_lake_dir(&dir).expect("reopen for pack build");
        let shard_refs: Vec<String> = lake
            .list_refs()
            .into_iter()
            .filter(|r| r.starts_with("crawl_shard"))
            .collect();
        for shard in &shard_refs {
            let t1 = Instant::now();
            let built = build_shard_posting_pack(&mut lake, shard, &tmp).expect("build pack");
            println!(
                "{}",
                serde_json::json!({
                    "phase": "pack-build", "shard": shard,
                    "segments": built.directory.segments.len(),
                    "buckets": built.directory.bucket_count,
                    "pack_chunks": built.directory.pack_chunks.len(),
                    "n_docs": built.directory.n_docs,
                    "distinct_terms": built.distinct_terms,
                    "postings": built.postings,
                    "pack_bytes": built.pack_bytes,
                    "directory_bytes": built.directory_bytes,
                    "ms": t1.elapsed().as_millis(),
                })
            );
        }
        iotadb::seal_to_dir(&lake, &dir).expect("seal pack");
    }
    println!(
        "{}",
        serde_json::json!({"phase": "pack-build-total", "ms": t0.elapsed().as_millis()})
    );
    let (_, _, pack_kinds) = manifest_toc_kinds(&dir);
    println!("{}", serde_json::json!({"phase": "manifest-toc-pack", "postpack_entries": pack_kinds}));

    // ── 6. pack: the same lake from disk, the same queries, no segment opened ──────────────
    let lake = validate_lake_dir(&dir).expect("reopen pack");
    let pack_results = run_queries(&lake, &queries, "pack", cold, &dir);
    let pack_health = iotadb::corpus_ingest::posting_pack_health(&lake, "crawl_shard");
    println!(
        "{}",
        serde_json::json!({
            "phase": "pack-health",
            "shards": pack_health.len(),
            "with_pack": pack_health.iter().filter(|s| s.pack_present).count(),
            "bound_to_current_head": pack_health.iter().filter(|s| s.bound_to_current_head).count(),
        })
    );

    // ── parity: the pack path must return exactly what the scan returned ────────────────────
    for (scan, packed) in scan_results.iter().zip(pack_results.iter()) {
        assert_eq!(scan.query, packed.query);
        assert_eq!(
            scan.hits, packed.hits,
            "query `{}`: the pack path must answer exactly what the scan answers (same hits, same scores, same order)",
            scan.query
        );
        assert!(packed.stats.pack, "query `{}`: expected the posting pack to be used", scan.query);
        assert_eq!(
            packed.stats.segment_reads, 0,
            "query `{}`: the pack path must open no segment",
            scan.query
        );
    }
    println!(
        "{}",
        serde_json::json!({
            "phase": "pack-parity",
            "verdict": "pack hits == scan hits for every query",
            "scan_segment_bytes_total": scan_results.iter().map(|r| r.stats.segment_bytes_read).sum::<u64>(),
            "addressed_segment_bytes_total": addressed_results.iter().map(|r| r.stats.segment_bytes_read).sum::<u64>(),
            "pack_bytes_total": pack_results.iter().map(|r| r.stats.pack_bytes_read).sum::<u64>(),
            "now_ns": now_ns(),
        })
    );

    dump_corpus_stats(&lake, &queries);
    println!(
        "{}",
        serde_json::json!({
            "phase": "parity",
            "verdict": "addressed hits == scan hits for every query",
            "scan_segment_bytes_total": scan_results.iter().map(|r| r.stats.segment_bytes_read).sum::<u64>(),
            "addressed_segment_bytes_total": addressed_results.iter().map(|r| r.stats.segment_bytes_read).sum::<u64>(),
            "now_ns": now_ns(),
        })
    );
}

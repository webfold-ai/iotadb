//! `iotadb-corpus-ingest`: Sharded `LXS3` + `Lorelake` + `s3_loop` Common Crawl / JSONL Ingest CLI.
//!
//! Ingests streaming Common Crawl WARC (or compact JSONL), applies TLD/host filtering, URL canonicalisation,
//! 64-bit SimHash near-duplicate suppression, strips raw HTML in-memory (**0 bytes of raw HTML stored**),
//! partitions across deterministic shards by host, builds deterministic `LXS3` BM25 segments and compact
//! metadata/excerpt chunks in `Lorelake`, seals to NVMe, and optionally publishes to S3.
//!
//! ```text
//! iotadb-corpus-ingest --input sample.warc.gz --tld .au --shards 4 --out-dir /data/lake
//! iotadb-corpus-ingest --input crawl1.jsonl --input crawl2.jsonl --batch-docs 25000 --resume --out-dir /data/lake
//! ```

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use iotadb::corpus_ingest::{
    parse_jsonl_line, IngestConfig, StreamingIngester, WarcStreamReader,
};
use iotadb::s3_loop::{Client as S3Client, Stats as S3Stats};

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn collect_inputs(args: &[String]) -> Vec<String> {
    let mut inputs = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--input" {
            let mut j = i + 1;
            while j < args.len() && !args[j].starts_with("--") {
                inputs.push(args[j].clone());
                j += 1;
            }
            i = j;
        } else {
            i += 1;
        }
    }
    inputs
}

fn has_flag(args: &[String], name: &str) -> bool {
    args.iter().any(|a| a == name)
}

const USAGE: &str = r#"usage: iotadb-corpus-ingest --input <file>... [options]

Options:
  --input <path>           Input WARC (.warc, .warc.gz) or JSONL (.jsonl, .jsonl.gz), or - for stdin (can be repeated)
  --format warc|jsonl      Force input format (default: auto-detect by extension/magic)
  --batch-docs <N>         Number of documents per immutable batch in Lorelake (default: 25000)
  --max-docs <N>           Stop after indexing N documents
  --resume                 Resume from existing Lorelake directory (monotonically continuing doc_ids)
  --tld <suffix>           TLD suffix filter (e.g. .au for sovereign Tier 1 ingest)
  --host-allowlist <path>  File containing allowed hosts (one per line, for Tier 2)
  --shards <N>             Number of deterministic shards (default: 4)
  --shard-prefix <name>    Ref prefix for shards (default: crawl_shard)
  --out-dir <dir>          Directory to seal Lorelake to (default: ./lake_data)
  --s3-publish             Publish sealed chunks and manifests to S3 via s3_loop
  --s3-endpoint <url>      S3 endpoint URL (or env IOTADB_S3_ENDPOINT)
  --s3-bucket <bucket>     S3 bucket name (or env IOTADB_S3_BUCKET)
  --s3-region <region>     S3 region (default: auto or env IOTADB_S3_REGION)
  --s3-access-key <key>    S3 access key (or env IOTADB_S3_ACCESS_KEY)
  --s3-secret-key <key>    S3 secret key (or env IOTADB_S3_SECRET_KEY)
"#;

fn fail(msg: &str) -> ExitCode {
    eprintln!("iotadb-corpus-ingest error: {msg}");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || has_flag(&args, "--help") || has_flag(&args, "-h") {
        eprintln!("{USAGE}");
        return ExitCode::from(0);
    }

    let input_paths = collect_inputs(&args);
    if input_paths.is_empty() {
        return fail("missing required --input parameter");
    }

    let tld = arg(&args, "--tld");
    let host_allowlist_path = arg(&args, "--host-allowlist");
    let n_shards: usize = arg(&args, "--shards")
        .and_then(|s| s.parse().ok())
        .unwrap_or(4);
    let shard_prefix = arg(&args, "--shard-prefix").unwrap_or_else(|| "crawl_shard".to_string());
    let out_dir = arg(&args, "--out-dir").unwrap_or_else(|| "./lake_data".to_string());
    let s3_publish = has_flag(&args, "--s3-publish");
    let resume = has_flag(&args, "--resume");
    let batch_docs: usize = arg(&args, "--batch-docs")
        .and_then(|s| s.parse().ok())
        .unwrap_or(25_000);
    let max_docs: Option<usize> = arg(&args, "--max-docs").and_then(|s| s.parse().ok());
    let forced_format = arg(&args, "--format");

    let host_allowlist = if let Some(path) = host_allowlist_path {
        let f = match File::open(&path) {
            Ok(f) => f,
            Err(e) => return fail(&format!("cannot open host allowlist {path}: {e}")),
        };
        let mut set = HashSet::new();
        for line in BufReader::new(f).lines().map_while(Result::ok) {
            let trimmed = line.trim();
            if !trimmed.is_empty() && !trimmed.starts_with('#') {
                set.insert(trimmed.to_ascii_lowercase());
            }
        }
        Some(set)
    } else {
        None
    };

    let config = IngestConfig {
        tld,
        host_allowlist,
        n_shards,
        shard_prefix,
    };

    println!("iotadb-corpus-ingest starting:");
    println!("  Inputs:       {} file(s)", input_paths.len());
    for inp in &input_paths {
        println!("    - {inp}");
    }
    println!("  Shards:       {n_shards}");
    println!("  Batch docs:   {batch_docs}");
    if let Some(max) = max_docs {
        println!("  Max docs:     {max}");
    }
    if let Some(ref t) = config.tld {
        println!("  TLD filter:   {t}");
    }
    if let Some(ref al) = config.host_allowlist {
        println!("  Allowlist:    {} hosts", al.len());
    }
    println!("  Output dir:   {out_dir}");

    let existing_lake = if resume {
        let p = Path::new(&out_dir);
        if p.exists() {
            match iotadb::load_from_dir(64, 256, 1024, p) {
                Ok(Some(lake)) => {
                    println!("  Resuming from existing Lorelake at {out_dir}");
                    Some(lake)
                }
                Ok(None) => {
                    println!("  No previous lake found at {out_dir}; starting fresh");
                    None
                }
                Err(e) => {
                    eprintln!("warning: cannot load existing lake from {out_dir} ({e}); starting fresh");
                    None
                }
            }
        } else {
            None
        }
    } else {
        None
    };

    let mut ingester = StreamingIngester::new(config, batch_docs, max_docs, existing_lake);
    let t0 = Instant::now();
    let mut hit_max_docs = false;
    let mut ns_read: u64 = 0;

    for input_path in &input_paths {
        if hit_max_docs {
            break;
        }

        // Determine reader
        let (reader, format_hint): (Box<dyn Read + Send>, &str) = if input_path == "-" {
            (Box::new(io::stdin()), "stream")
        } else {
            let file = match File::open(input_path) {
                Ok(f) => f,
                Err(e) => return fail(&format!("cannot open input file {input_path}: {e}")),
            };
            (Box::new(file), input_path.as_str())
        };

        let is_jsonl = forced_format.as_deref() == Some("jsonl")
            || (forced_format.is_none() && (format_hint.contains(".jsonl") || format_hint.contains(".json")));

        if is_jsonl {
            // Byte lines, lossy UTF-8: `lines().map_while(Result::ok)` stopped the whole file at the
            // first line with invalid UTF-8. A bad line is skipped and counted instead.
            let mut buf_reader = BufReader::new(reader);
            let mut raw_line = Vec::new();
            loop {
                raw_line.clear();
                match buf_reader.read_until(b'\n', &mut raw_line) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("warning: JSONL read error in {input_path}: {e}");
                        break;
                    }
                }
                let line = String::from_utf8_lossy(&raw_line);
                if line.trim().is_empty() {
                    continue;
                }
                match parse_jsonl_line(&line) {
                    Some(rec) => {
                        if !ingester.process_record(rec) {
                            hit_max_docs = true;
                            break;
                        }
                    }
                    None => ingester.stats.input_records_malformed += 1,
                }
            }
        } else {
            // WARC reader
            let mut warc_reader = match WarcStreamReader::new(reader) {
                Ok(w) => w,
                Err(e) => return fail(&format!("cannot initialize WARC stream from {input_path}: {e}")),
            };
            loop {
                let t_read = Instant::now();
                let next = warc_reader.next_record();
                ns_read += t_read.elapsed().as_nanos() as u64;
                match next {
                    Ok(Some(rec)) => {
                        if !ingester.process_record(rec) {
                            hit_max_docs = true;
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        eprintln!("warning: WARC stream error in {input_path}: {e}");
                        break;
                    }
                }
            }
            ingester.stats.warc_records_skipped += warc_reader.skipped_records();
        }
    }

    let corpus = ingester.finish();
    let duration = t0.elapsed();

    // Seal Lorelake to out_dir
    let out_path = Path::new(&out_dir);
    if let Err(e) = std::fs::create_dir_all(out_path) {
        return fail(&format!("cannot create output dir {out_dir}: {e}"));
    }

    let t_seal = Instant::now();
    match corpus.seal_to(out_path) {
        Ok(report) => {
            println!("Lorelake sealed to {}:", out_path.display());
            println!("  Chunks written: {}", report.chunks_written);
            println!("  Chunks skipped: {}", report.chunks_skipped);
            println!("  Bytes written:  {} bytes", report.bytes_written);
        }
        Err(e) => return fail(&format!("cannot seal Lorelake to {out_dir}: {e}")),
    }

    // Optional S3 publish
    if s3_publish {
        let endpoint = arg(&args, "--s3-endpoint")
            .or_else(|| std::env::var("IOTADB_S3_ENDPOINT").ok())
            .unwrap_or_else(|| "http://127.0.0.1:8080".to_string());
        let bucket = arg(&args, "--s3-bucket")
            .or_else(|| std::env::var("IOTADB_S3_BUCKET").ok())
            .unwrap_or_else(|| "corpus-lake".to_string());
        let region = arg(&args, "--s3-region")
            .or_else(|| std::env::var("IOTADB_S3_REGION").ok())
            .unwrap_or_else(|| "auto".to_string());
        let access_key = arg(&args, "--s3-access-key")
            .or_else(|| std::env::var("IOTADB_S3_ACCESS_KEY").ok())
            .unwrap_or_else(|| "test-key".to_string());
        let secret_key = arg(&args, "--s3-secret-key")
            .or_else(|| std::env::var("IOTADB_S3_SECRET_KEY").ok())
            .unwrap_or_else(|| "test-secret".to_string());

        println!("Publishing to S3 ({endpoint}/{bucket})...");
        match S3Client::from_endpoint(&endpoint, bucket, &access_key, &secret_key, &region, 4) {
            Ok(client) => {
                let mut s3_stats = S3Stats::default();
                match corpus.publish_to_s3(&client, &mut s3_stats) {
                    Ok(reports) => {
                        println!("S3 publish complete ({} refs published):", reports.len());
                        println!("  Bytes uploaded:   {} bytes", s3_stats.bytes_uploaded);
                        println!("  Wall time:        {} ms", s3_stats.wall_ms);
                    }
                    Err(e) => eprintln!("warning: S3 publish failed: {e}"),
                }
            }
            Err(e) => eprintln!("warning: cannot create S3 client: {e}"),
        }
    }

    let docs_per_sec = if duration.as_secs_f64() > 0.0 {
        corpus.stats.docs_indexed as f64 / duration.as_secs_f64()
    } else {
        corpus.stats.docs_indexed as f64
    };

    println!("\n=== Corpus Ingest Summary ===");
    println!("  Docs seen:           {}", corpus.stats.docs_seen);
    println!("  TLD filtered:        {}", corpus.stats.docs_tld_filtered);
    println!("  Host filtered:       {}", corpus.stats.docs_host_filtered);
    println!("  SimHash duplicates:  {}", corpus.stats.docs_simhash_deduped);
    println!("  Docs indexed:        {}", corpus.stats.docs_indexed);
    println!("  WARC records skipped:{}", corpus.stats.warc_records_skipped);
    println!("  Extract panics:      {}", corpus.stats.docs_extract_panicked);
    println!("  Malformed inputs:    {}", corpus.stats.input_records_malformed);
    println!("  Raw HTML dropped:    {} bytes (0 bytes stored)", corpus.stats.raw_html_bytes_dropped);
    println!("  LXS3 index bytes:    {} bytes", corpus.stats.lxs3_bytes);
    println!("  Metadata chunk bytes:{} bytes", corpus.stats.metadata_bytes);
    println!("  Total time:          {:.3} s", duration.as_secs_f64());
    println!("  Throughput:          {:.1} docs/s", docs_per_sec);
    {
        let s = &corpus.stats;
        let secs = duration.as_secs_f64().max(1e-9);
        let ms = |ns: u64| ns as f64 / 1e6;
        let filter_dedupe = s.ns_process_total.saturating_sub(s.ns_extract + s.ns_flush);
        println!("  Pages/s (200-responses read): {:.1}", s.docs_seen as f64 / secs);
        println!("  Body MB/s (uncompressed):     {:.1}", s.raw_bytes_processed as f64 / 1e6 / secs);
        println!("  Stage ms: read(gunzip+WARC parse)={:.0} filter+dedupe={:.0} extract+simhash={:.0} index_write(bm25+commit)={:.0} seal+publish={:.0}",
            ms(ns_read), ms(filter_dedupe), ms(s.ns_extract), ms(s.ns_flush), t_seal.elapsed().as_secs_f64() * 1e3);
    }

    ExitCode::from(0)
}

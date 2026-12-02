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
  --compact               Offline manifest compaction (flattens all live batches); no --input needed
  --s3-bearer-key-file <path> Owner-only Bearer key file (or IOTADB_S3_BEARER_KEY_FILE)
  --s3-publish             Publish sealed chunks and manifests to S3 via s3_loop
  --s3-endpoint <url>      S3 endpoint URL (or env IOTADB_S3_ENDPOINT)
  --s3-bucket <bucket>     S3 bucket name (or env IOTADB_S3_BUCKET)
  --s3-region <region>     S3 region (default: auto or env IOTADB_S3_REGION)
  --s3-access-key <key>    S3 access key (or env IOTADB_S3_ACCESS_KEY)
  --s3-secret-key <key>    S3 secret key (or env IOTADB_S3_SECRET_KEY)
  --s3-key-file <path>     File holding an iotaDB key, used as both S3 access key id and secret against an iotaDB
                           server's /s3 face (or env IOTADB_S3_KEY_FILE); not with --s3-access-key/--s3-secret-key
A failed S3 publish (including 401/403) exits non-zero.
"#;

fn fail(msg: &str) -> ExitCode {
    eprintln!("iotadb-corpus-ingest error: {msg}");
    ExitCode::from(2)
}

/// The S3 access key and secret. `key_file` is an iotaDB key kept in a file (`--s3-key-file` / `IOTADB_S3_KEY_FILE`):
/// the server's `/s3` face reads the SigV4 access key id as the iotaDB key, so the key is both the id and the secret.
/// It cannot be combined with explicit keys (that would be ambiguous), and a missing or empty file is an error.
/// With neither, the historical `test-key`/`test-secret` pair is kept (an unauthenticated local test server).
fn resolve_s3_keys(
    access: Option<String>,
    secret: Option<String>,
    key_file: Option<&str>,
) -> Result<(String, String), String> {
    match key_file {
        Some(path) => {
            if access.is_some() || secret.is_some() {
                return Err("--s3-key-file (IOTADB_S3_KEY_FILE) cannot be combined with --s3-access-key/--s3-secret-key".into());
            }
            let raw = std::fs::read_to_string(path)
                .map_err(|e| format!("cannot read the S3 key file {path}: {e}"))?;
            let key = raw.trim().to_string();
            if key.is_empty() {
                return Err(format!("the S3 key file {path} is empty"));
            }
            Ok((key.clone(), key))
        }
        None => Ok((
            access.unwrap_or_else(|| "test-key".to_string()),
            secret.unwrap_or_else(|| "test-secret".to_string()),
        )),
    }
}

/// Publish every shard ref. Any failure (client, a refused request such as 401/403, a failed chunk) is an `Err`.
fn publish_corpus(
    corpus: &iotadb::corpus_ingest::ShardedCorpus,
    endpoint: &str,
    bucket: &str,
    access_key: &str,
    secret_key: &str,
    region: &str,
    bearer_file: Option<&Path>,
) -> Result<S3Stats, String> {
    let mut client = S3Client::from_endpoint(endpoint, bucket.to_string(), access_key, secret_key, region, 4)
        .map_err(|e| format!("cannot create the S3 client for {endpoint}: {e}"))?;
    if let Some(path) = bearer_file {
        client.set_bearer_key_file(path).map_err(|_| "cannot read S3 Bearer credential file".to_string())?;
    }
    let mut stats = S3Stats::default();
    corpus
        .publish_to_s3(&client, &mut stats)
        .map_err(|e| format!("S3 publish to {endpoint}/{bucket} failed: {e}"))?;
    Ok(stats)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || has_flag(&args, "--help") || has_flag(&args, "-h") {
        eprintln!("{USAGE}");
        return ExitCode::from(0);
    }

    if has_flag(&args, "--compact") {
        let dir = arg(&args, "--out-dir").unwrap_or_else(|| "./lake_data".into());
        return match iotadb::corpus_ingest::compact_lake_dir(Path::new(&dir)) {
            Ok(report) => { println!("{}", serde_json::to_string(&report).unwrap()); ExitCode::SUCCESS }
            Err(e) => fail(&format!("compaction failed: {e}")),
        };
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
        let key_file = arg(&args, "--s3-key-file").or_else(|| std::env::var("IOTADB_S3_KEY_FILE").ok());
        let (access_key, secret_key) = match resolve_s3_keys(
            arg(&args, "--s3-access-key").or_else(|| std::env::var("IOTADB_S3_ACCESS_KEY").ok()),
            arg(&args, "--s3-secret-key").or_else(|| std::env::var("IOTADB_S3_SECRET_KEY").ok()),
            key_file.as_deref(),
        ) {
            Ok(k) => k,
            Err(e) => return fail(&e),
        };

        println!("Publishing to S3 ({endpoint}/{bucket})...");
        // A failed publish is a failed run: the lake is sealed locally, but a caller that checks the exit status
        // (the tier-1 ingest script does, through `set -e`) must not record this input as done.
        let bearer_file = arg(&args, "--s3-bearer-key-file").or_else(|| std::env::var("IOTADB_S3_BEARER_KEY_FILE").ok());
        match publish_corpus(&corpus, &endpoint, &bucket, &access_key, &secret_key, &region, bearer_file.as_deref().map(Path::new)) {
            Ok(s3_stats) => {
                println!("S3 publish complete:");
                println!("  Bytes uploaded:   {} bytes", s3_stats.bytes_uploaded);
                println!("  Wall time:        {} ms", s3_stats.wall_ms);
            }
            Err(e) => return fail(&e),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    use iotadb::corpus_ingest::{ingest_records, RawRecord};

    /// A server that answers every request with `status` (a stand-in for an iotaDB server that refuses the key).
    fn refusing_server(status: u16) -> String {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        std::thread::spawn(move || {
            for conn in l.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut rd = BufReader::new(conn.try_clone().unwrap());
                    let mut out = conn;
                    loop {
                        let mut len = 0usize;
                        let mut got_any = false;
                        loop {
                            let mut line = String::new();
                            match rd.read_line(&mut line) {
                                Ok(0) | Err(_) => return,
                                Ok(_) => {}
                            }
                            got_any = true;
                            if line == "\r\n" {
                                break;
                            }
                            if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                                len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        if !got_any {
                            return;
                        }
                        let mut body = vec![0u8; len];
                        if rd.read_exact(&mut body).is_err() {
                            return;
                        }
                        let resp = format!("HTTP/1.1 {status} X\r\ncontent-length: 0\r\n\r\n");
                        if out.write_all(resp.as_bytes()).is_err() {
                            return;
                        }
                    }
                });
            }
        });
        format!("http://{addr}")
    }

    fn tiny_corpus() -> iotadb::corpus_ingest::ShardedCorpus {
        let docs = vec![RawRecord {
            url: "https://bom.gov.au/cyclone/forecast".to_string(),
            warc_record_id: "urn:uuid:w1".to_string(),
            warc_date: "2026-11-28T05:00:00Z".to_string(),
            html_or_text: "<html><head><title>Cyclone</title></head><body><p>Severe tropical cyclone warning for the coast.</p></body></html>".to_string(),
            is_html: true,
            title: None,
        }];
        let config = IngestConfig {
            tld: Some(".au".to_string()),
            host_allowlist: None,
            n_shards: 1,
            shard_prefix: "crawl_shard".to_string(),
        };
        ingest_records(docs, &config)
    }

    #[test]
    fn a_publish_the_server_refuses_with_401_or_403_is_an_error_not_a_warning() {
        let corpus = tiny_corpus();
        for status in [401u16, 403] {
            let endpoint = refusing_server(status);
            let err = publish_corpus(&corpus, &endpoint, "b", "k", "k", "auto", None)
                .expect_err("a refused publish must be an Err (exit non-zero)");
            assert!(err.contains(&endpoint), "names the endpoint: {err}");
            assert!(
                err.contains(&status.to_string()),
                "names the status {status}: {err}"
            );
        }
    }

    #[test]
    fn the_key_file_is_the_access_key_id_and_the_secret_and_a_bad_file_is_an_error() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join(".test-data").join(format!("ingest-keytest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("keyfile");
        std::fs::write(&f, "tc_example\n").unwrap();
        let p = f.to_str().unwrap();
        assert_eq!(
            resolve_s3_keys(None, None, Some(p)).unwrap(),
            ("tc_example".to_string(), "tc_example".to_string())
        );
        assert!(
            resolve_s3_keys(Some("a".into()), None, Some(p)).is_err(),
            "ambiguous with an explicit key"
        );
        std::fs::write(&f, "  \n").unwrap();
        assert!(resolve_s3_keys(None, None, Some(p)).is_err(), "empty file");
        assert!(resolve_s3_keys(None, None, Some("/no/such/keyfile")).is_err());
        assert_eq!(
            resolve_s3_keys(None, None, None).unwrap(),
            ("test-key".to_string(), "test-secret".to_string())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

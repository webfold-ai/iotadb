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
    parse_jsonl_line, IngestConfig, RawRecord, StreamingIngester, WarcFilter, WarcMode,
    WarcStreamReader,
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
  --format warc|wet|jsonl  Force input format (default: auto-detect by extension)
  --workers <N>           Parallel file readers (default: available cores, at most 16)
                           File order is preserved; all streams are validated even after --max-docs
  --batch-docs <N>         Number of documents per immutable batch in Lorelake (default: 25000)
  --max-docs <N>           Stop after indexing N documents
  --resume                 Resume from existing Lorelake directory (monotonically continuing doc_ids)
  --tld <suffix>           TLD suffix filter (e.g. .au for sovereign Tier 1 ingest)
  --host-allowlist <path>  File containing allowed hosts (one per line, for Tier 2)
  --shards <N>             Number of deterministic shards (default: 4)
  --shard-prefix <name>    Ref prefix for shards (default: crawl_shard)
  --out-dir <dir>          Directory to seal Lorelake to (default: ./lake_data)
  --compact               Offline manifest compaction (flattens all live batches); no --input needed
  --build-termdir         Offline term-directory build (one addressed directory per shard ref); no --input needed
  --build-postpack        Offline contiguous posting-pack build (one byte range per term per shard ref); no --input needed
  --build-docindex        Offline doc-id metadata index (one seek per hit instead of a manifest walk); no --input needed
  --tmp-dir <path>        Scratch directory for --build-postpack spill files (default: <out-dir>/.postpack-tmp)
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
    let mut client = S3Client::from_endpoint(
        endpoint,
        bucket.to_string(),
        access_key,
        secret_key,
        region,
        4,
    )
    .map_err(|e| format!("cannot create the S3 client for {endpoint}: {e}"))?;
    if let Some(path) = bearer_file {
        client
            .set_bearer_key_file(path)
            .map_err(|_| "cannot read S3 Bearer credential file".to_string())?;
    }
    let mut stats = S3Stats::default();
    corpus
        .publish_to_s3(&client, &mut stats)
        .map_err(|e| format!("S3 publish to {endpoint}/{bucket} failed: {e}"))?;
    Ok(stats)
}

#[derive(Default)]
struct ReadStats {
    skipped: u64,
    malformed: u64,
    filtered: FilterStats,
    ns_read: u64,
}

#[derive(Default)]
struct FilterStats {
    tld: u64,
    host: u64,
    bytes: u64,
}

impl FilterStats {
    fn apply(self, stats: &mut iotadb::corpus_ingest::IngestStats) {
        stats.raw_bytes_processed += self.bytes;
        stats.docs_seen += self.tld + self.host;
        stats.docs_tld_filtered += self.tld;
        stats.docs_host_filtered += self.host;
    }
}

enum InputEvent {
    Record(RawRecord, FilterStats),
    Done(io::Result<ReadStats>),
}

/// Permit enough lookahead to keep gzip workers busy even for sparse TLD matches, without
/// allowing a queue of hostile 64-MiB records to multiply the memory bound. Each worker may hold
/// 16 MiB queued (or one oversized record); each worker can additionally hold one pending record.
#[derive(Default)]
struct ReadBudget {
    bytes: std::sync::Mutex<usize>,
    ready: std::sync::Condvar,
}

impl ReadBudget {
    fn reserve(&self, len: usize) {
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        while *bytes != 0 && bytes.saturating_add(len) > 16 * 1024 * 1024 {
            bytes = self.ready.wait(bytes).unwrap_or_else(|e| e.into_inner());
        }
        *bytes += len;
    }

    fn release(&self, len: usize) {
        let mut bytes = self.bytes.lock().unwrap_or_else(|e| e.into_inner());
        *bytes -= len;
        self.ready.notify_one();
    }
}

fn read_input(
    path: &str,
    format: Option<&str>,
    filter: WarcFilter,
    tx: &std::sync::mpsc::SyncSender<InputEvent>,
    budget: &ReadBudget,
) -> io::Result<ReadStats> {
    let reader: Box<dyn Read + Send> = if path == "-" {
        Box::new(io::stdin())
    } else {
        Box::new(File::open(path)?)
    };
    let jsonl = format == Some("jsonl")
        || (format.is_none() && (path.contains(".jsonl") || path.contains(".json")));
    let mut stats = ReadStats::default();
    let send = |rec: RawRecord, filtered| {
        let len = rec.html_or_text.len();
        budget.reserve(len);
        if tx.send(InputEvent::Record(rec, filtered)).is_err() {
            budget.release(len);
            false
        } else {
            true
        }
    };
    if jsonl {
        let mut reader = BufReader::with_capacity(256 * 1024, reader);
        let mut magic = [0; 2];
        let mut n = 0;
        while n < magic.len() {
            let count = reader.read(&mut magic[n..])?;
            if count == 0 {
                break;
            }
            n += count;
        }
        let chained = io::Cursor::new(magic[..n].to_vec()).chain(reader);
        let decoded: Box<dyn Read + Send> = if n == 2 && magic == [0x1f, 0x8b] {
            Box::new(flate2::read::MultiGzDecoder::new(chained))
        } else {
            Box::new(chained)
        };
        let mut reader = BufReader::with_capacity(256 * 1024, decoded);
        let mut line = Vec::new();
        loop {
            line.clear();
            let start = Instant::now();
            let count = reader.read_until(b'\n', &mut line)?;
            stats.ns_read += start.elapsed().as_nanos() as u64;
            if count == 0 {
                break;
            }
            let line = String::from_utf8_lossy(&line);
            if line.trim().is_empty() {
                continue;
            }
            match parse_jsonl_line(&line) {
                Some(rec) => {
                    if !send(rec, FilterStats::default()) {
                        break;
                    }
                }
                None => stats.malformed += 1,
            }
        }
    } else {
        let mode = match format {
            Some("warc") => WarcMode::Warc,
            Some("wet") => WarcMode::Wet,
            _ if path.contains(".warc.wet") || path.contains(".wet.gz") => WarcMode::Wet,
            _ => WarcMode::Auto,
        };
        let mut reader = WarcStreamReader::with_options(reader, mode, filter)?;
        let mut reported = FilterStats::default();
        loop {
            let start = Instant::now();
            let record = reader.next_record()?;
            stats.ns_read += start.elapsed().as_nanos() as u64;
            match record {
                Some(rec) => {
                    let filtered = FilterStats {
                        tld: reader.tld_filtered_early - reported.tld,
                        host: reader.host_filtered_early - reported.host,
                        bytes: reader.bytes_filtered_early - reported.bytes,
                    };
                    reported = FilterStats {
                        tld: reader.tld_filtered_early,
                        host: reader.host_filtered_early,
                        bytes: reader.bytes_filtered_early,
                    };
                    if !send(rec, filtered) {
                        break;
                    }
                }
                None => break,
            }
        }
        stats.skipped = reader.skipped_records();
        stats.filtered = FilterStats {
            tld: reader.tld_filtered_early - reported.tld,
            host: reader.host_filtered_early - reported.host,
            bytes: reader.bytes_filtered_early - reported.bytes,
        };
    }
    Ok(stats)
}

/// Bounded per-worker queues preserve input order and therefore dedup winners/doc IDs regardless
/// of worker scheduling. The writer never shares mutable index/LSH state with reader threads.
/// Drain every stream even after max-docs, so corruption cannot be reported as successful ingest.
fn ingest_inputs(
    paths: &[String],
    format: Option<&str>,
    workers: usize,
    ingester: &mut StreamingIngester,
) -> Result<u64, String> {
    use std::sync::mpsc::sync_channel;
    let n_workers = workers.min(paths.len()).max(1);
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..n_workers).map(|_| sync_channel(256)).unzip();
    let budgets: Vec<_> = (0..n_workers).map(|_| ReadBudget::default()).collect();
    let filter = WarcFilter::from_config(&ingester.config);
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for worker in 0..n_workers {
            let tx = &senders[worker];
            let budget = &budgets[worker];
            let filter = &filter;
            handles.push(scope.spawn(move || {
                for idx in (worker..paths.len()).step_by(n_workers) {
                    // Always send a terminal result, including a panic; otherwise a receiver whose
                    // sender is retained by the pool could wait forever.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        read_input(&paths[idx], format, filter.clone(), tx, budget)
                    }))
                    .unwrap_or_else(|_| Err(io::Error::other("input worker panicked")));
                    if tx.send(InputEvent::Done(result)).is_err() {
                        break;
                    }
                }
            }));
        }
        let mut ns_read = 0;
        let mut hit_max = false;
        let mut error = None;
        for (idx, path) in paths.iter().enumerate() {
            let worker = idx % n_workers;
            let rx = &receivers[worker];
            loop {
                match rx.recv() {
                    Ok(InputEvent::Record(rec, filtered)) => {
                        budgets[worker].release(rec.html_or_text.len());
                        if !hit_max {
                            filtered.apply(&mut ingester.stats);
                            hit_max = !ingester.process_record(rec);
                        }
                    }
                    Ok(InputEvent::Done(result)) => {
                        match result {
                            Ok(s) => {
                                ns_read += s.ns_read;
                                ingester.stats.warc_records_skipped += s.skipped;
                                ingester.stats.input_records_malformed += s.malformed;
                                if !hit_max {
                                    s.filtered.apply(&mut ingester.stats);
                                }
                            }
                            Err(e) => {
                                error.get_or_insert_with(|| format!("input {path}: {e}"));
                            }
                        }
                        break;
                    }
                    Err(e) => {
                        error.get_or_insert_with(|| e.to_string());
                        break;
                    }
                }
            }
        }
        for handle in handles {
            if handle.join().is_err() {
                error.get_or_insert_with(|| "input worker panicked".into());
            }
        }
        match error {
            Some(e) => Err(e),
            None => Ok(ns_read),
        }
    })
}

fn main() -> ExitCode {
    run(std::env::args().skip(1).collect())
}

/// `--build-termdir`: read the sealed lake, build one term-addressed directory per shard ref, and
/// seal the result back. This is the ONE pass that reads every segment; after it a search resolves
/// its segments through the directory. It writes only new chunks, one new manifest per shard and
/// the refs file — no existing chunk or manifest is rewritten.
fn build_term_directories(dir: &Path, shard_prefix: &str) -> ExitCode {
    let mut lake = match iotadb::corpus_ingest::validate_lake_dir(dir) {
        Ok(lake) => lake,
        Err(e) => return fail(&format!("cannot load the lake in {}: {e}", dir.display())),
    };
    let shards: Vec<String> = lake
        .list_refs()
        .into_iter()
        .filter(|r| r.starts_with(shard_prefix))
        .collect();
    if shards.is_empty() {
        return fail(&format!("no shard ref starts with `{shard_prefix}`"));
    }
    for shard in &shards {
        let t0 = Instant::now();
        match iotadb::corpus_ingest::build_shard_term_directory(&mut lake, shard) {
            Ok(directory) => println!(
                "{}",
                serde_json::json!({
                    "shard": shard,
                    "segments": directory.segments.len(),
                    "buckets": directory.bucket_count,
                    "n_docs": directory.n_docs,
                    "distinct_terms": directory.segments.iter().map(|s| s.terms).sum::<u64>(),
                    "ms": t0.elapsed().as_millis() as u64,
                })
            ),
            Err(e) => return fail(&format!("term directory for {shard} failed: {e}")),
        }
    }
    match iotadb::seal_to_dir(&lake, dir) {
        Ok(report) => {
            println!(
                "{}",
                serde_json::json!({
                    "sealed": true, "chunks_written": report.chunks_written,
                    "chunks_skipped": report.chunks_skipped, "versions": report.versions,
                    "refs": report.refs, "bytes_written": report.bytes_written,
                })
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("seal failed: {e}")),
    }
}

/// `--build-postpack`: read the sealed lake, build one contiguous posting pack per shard ref, and
/// seal the result back. Like `--build-termdir` it reads every segment once and writes only new
/// chunks, one new manifest per shard and the refs file.
fn build_posting_packs(dir: &Path, shard_prefix: &str, tmp_dir: &Path) -> ExitCode {
    let mut lake = match iotadb::corpus_ingest::validate_lake_dir(dir) {
        Ok(lake) => lake,
        Err(e) => return fail(&format!("cannot load the lake in {}: {e}", dir.display())),
    };
    let shards: Vec<String> = lake
        .list_refs()
        .into_iter()
        .filter(|r| r.starts_with(shard_prefix))
        .collect();
    if shards.is_empty() {
        return fail(&format!("no shard ref starts with `{shard_prefix}`"));
    }
    for shard in &shards {
        let t0 = Instant::now();
        match iotadb::corpus_ingest::build_shard_posting_pack(&mut lake, shard, tmp_dir) {
            Ok(built) => println!(
                "{}",
                serde_json::json!({
                    "shard": shard,
                    "segments": built.directory.segments.len(),
                    "buckets": built.directory.bucket_count,
                    "pack_chunks": built.directory.pack_chunks.len(),
                    "n_docs": built.directory.n_docs,
                    "distinct_terms": built.distinct_terms,
                    "postings": built.postings,
                    "pack_bytes": built.pack_bytes,
                    "directory_bytes": built.directory_bytes,
                    "ms": t0.elapsed().as_millis() as u64,
                })
            ),
            Err(e) => return fail(&format!("posting pack for {shard} failed: {e}")),
        }
    }
    match iotadb::seal_to_dir(&lake, dir) {
        Ok(report) => {
            println!(
                "{}",
                serde_json::json!({
                    "sealed": true, "chunks_written": report.chunks_written,
                    "chunks_skipped": report.chunks_skipped, "versions": report.versions,
                    "refs": report.refs, "bytes_written": report.bytes_written,
                })
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("seal failed: {e}")),
    }
}

/// Peak resident set of this process in KiB (Linux `VmHWM`). This is a process high-water
/// mark, not a build cost: it may already have been reached by loading the lake.
fn peak_rss_kb() -> Option<u64> {
    status_kb("VmHWM:")
}

/// Current resident set in KiB (Linux `VmRSS`), for the per-shard build delta.
fn rss_kb() -> Option<u64> {
    status_kb("VmRSS:")
}

fn status_kb(key: &str) -> Option<u64> {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix(key))
                .and_then(|v| v.split_whitespace().next()?.parse().ok())
        })
}

/// `--build-docindex`: read the sealed lake, build one doc-id metadata index per shard ref, and
/// seal the result back. It writes only new chunks, one new manifest per shard and the refs
/// file — no existing chunk or manifest is rewritten. A shard already bound to its current head
/// is skipped, so a repeated run is a no-op.
fn build_doc_indexes(dir: &Path, shard_prefix: &str) -> ExitCode {
    let mut lake = match iotadb::corpus_ingest::validate_lake_dir(dir) {
        Ok(lake) => lake,
        Err(e) => return fail(&format!("cannot load the lake in {}: {e}", dir.display())),
    };
    let shards: Vec<String> = lake
        .list_refs()
        .into_iter()
        .filter(|r| r.starts_with(shard_prefix))
        .collect();
    if shards.is_empty() {
        return fail(&format!("no shard ref starts with `{shard_prefix}`"));
    }
    for shard in &shards {
        let t0 = Instant::now();
        let rss_before = rss_kb();
        let before = lake.resolve_ref(&iotadb::corpus_ingest::doc_index_ref(shard));
        match iotadb::corpus_ingest::build_shard_doc_index(&mut lake, shard) {
            Ok(index) => println!(
                "{}",
                serde_json::json!({
                    "shard": shard,
                    "chunks": index.chunks.len(),
                    "entries": index.entries,
                    "buckets": index.bucket_count,
                    "unchanged": before.as_ref() == lake.resolve_ref(&iotadb::corpus_ingest::doc_index_ref(shard)).as_ref(),
                    "rss_delta_kb": rss_kb().zip(rss_before).map(|(a, b)| a.saturating_sub(b)),
                    "vm_hwm_kb": peak_rss_kb(),
                    "ms": t0.elapsed().as_millis() as u64,
                })
            ),
            Err(e) => return fail(&format!("doc index for {shard} failed: {e}")),
        }
    }
    match iotadb::seal_to_dir(&lake, dir) {
        Ok(report) => {
            println!(
                "{}",
                serde_json::json!({
                    "sealed": true, "chunks_written": report.chunks_written,
                    "chunks_skipped": report.chunks_skipped, "versions": report.versions,
                    "refs": report.refs, "bytes_written": report.bytes_written,
                })
            );
            ExitCode::SUCCESS
        }
        Err(e) => fail(&format!("seal failed: {e}")),
    }
}

fn run(args: Vec<String>) -> ExitCode {
    if args.is_empty() || has_flag(&args, "--help") || has_flag(&args, "-h") {
        eprintln!("{USAGE}");
        return ExitCode::from(0);
    }

    if has_flag(&args, "--compact") {
        let dir = arg(&args, "--out-dir").unwrap_or_else(|| "./lake_data".into());
        return match iotadb::corpus_ingest::compact_lake_dir(Path::new(&dir)) {
            Ok(report) => {
                println!("{}", serde_json::to_string(&report).unwrap());
                ExitCode::SUCCESS
            }
            Err(e) => fail(&format!("compaction failed: {e}")),
        };
    }

    if has_flag(&args, "--build-termdir") {
        let dir = arg(&args, "--out-dir").unwrap_or_else(|| "./lake_data".into());
        let shard_prefix =
            arg(&args, "--shard-prefix").unwrap_or_else(|| "crawl_shard".to_string());
        return build_term_directories(Path::new(&dir), &shard_prefix);
    }
    if has_flag(&args, "--build-postpack") {
        let dir = arg(&args, "--out-dir").unwrap_or_else(|| "./lake_data".into());
        let shard_prefix =
            arg(&args, "--shard-prefix").unwrap_or_else(|| "crawl_shard".to_string());
        let tmp = arg(&args, "--tmp-dir").unwrap_or_else(|| format!("{dir}/.postpack-tmp"));
        return build_posting_packs(Path::new(&dir), &shard_prefix, Path::new(&tmp));
    }
    if has_flag(&args, "--build-docindex") {
        let dir = arg(&args, "--out-dir").unwrap_or_else(|| "./lake_data".into());
        let shard_prefix =
            arg(&args, "--shard-prefix").unwrap_or_else(|| "crawl_shard".to_string());
        return build_doc_indexes(Path::new(&dir), &shard_prefix);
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
    if forced_format
        .as_deref()
        .is_some_and(|f| !matches!(f, "warc" | "wet" | "jsonl"))
    {
        return fail("--format must be warc, wet, or jsonl");
    }
    let parallel_inputs = input_paths.len() > 1 && !input_paths.iter().any(|p| p == "-");
    let workers = match arg(&args, "--workers") {
        Some(n) => match n.parse::<usize>() {
            Ok(n @ 1..=16) => n,
            _ => return fail("--workers must be between 1 and 16"),
        },
        None if parallel_inputs => std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(input_paths.len().max(1))
            .clamp(1, 16),
        None => 1,
    };
    let workers = if parallel_inputs { workers } else { 1 };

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

    let query_visible_start = Instant::now();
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
                    return fail(&format!("cannot resume existing lake from {out_dir}: {e}"));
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
    println!("  Workers:      {workers}");
    let ns_read = match ingest_inputs(
        &input_paths,
        forced_format.as_deref(),
        workers,
        &mut ingester,
    ) {
        Ok(ns) => ns,
        Err(e) => return fail(&e),
    };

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
        let key_file =
            arg(&args, "--s3-key-file").or_else(|| std::env::var("IOTADB_S3_KEY_FILE").ok());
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
        let bearer_file = arg(&args, "--s3-bearer-key-file")
            .or_else(|| std::env::var("IOTADB_S3_BEARER_KEY_FILE").ok());
        match publish_corpus(
            &corpus,
            &endpoint,
            &bucket,
            &access_key,
            &secret_key,
            &region,
            bearer_file.as_deref().map(Path::new),
        ) {
            Ok(s3_stats) => {
                println!("S3 publish complete:");
                println!("  Bytes uploaded:   {} bytes", s3_stats.bytes_uploaded);
                println!("  Wall time:        {} ms", s3_stats.wall_ms);
            }
            Err(e) => return fail(&e),
        }
    }

    let seal_duration = t_seal.elapsed();
    let query_visible_duration = query_visible_start.elapsed();
    let docs_per_sec = if duration.as_secs_f64() > 0.0 {
        corpus.stats.docs_indexed as f64 / duration.as_secs_f64()
    } else {
        corpus.stats.docs_indexed as f64
    };

    println!("\n=== Corpus Ingest Summary ===");
    println!("  Docs seen:           {}", corpus.stats.docs_seen);
    println!("  TLD filtered:        {}", corpus.stats.docs_tld_filtered);
    println!("  Host filtered:       {}", corpus.stats.docs_host_filtered);
    println!(
        "  SimHash duplicates:  {}",
        corpus.stats.docs_simhash_deduped
    );
    println!("  Docs indexed:        {}", corpus.stats.docs_indexed);
    println!(
        "  WARC records skipped:{}",
        corpus.stats.warc_records_skipped
    );
    println!(
        "  Extract panics:      {}",
        corpus.stats.docs_extract_panicked
    );
    println!(
        "  Malformed inputs:    {}",
        corpus.stats.input_records_malformed
    );
    println!(
        "  Raw HTML dropped:    {} bytes (0 bytes stored)",
        corpus.stats.raw_html_bytes_dropped
    );
    println!("  LXS3 index bytes:    {} bytes", corpus.stats.lxs3_bytes);
    println!(
        "  Metadata chunk bytes:{} bytes",
        corpus.stats.metadata_bytes
    );
    println!("  Total time:          {:.6} s", duration.as_secs_f64());
    println!("  Throughput:          {:.3} docs/s", docs_per_sec);
    {
        let s = &corpus.stats;
        let secs = duration.as_secs_f64().max(1e-9);
        let ms = |ns: u64| ns as f64 / 1e6;
        let filter_dedupe = s.ns_process_total.saturating_sub(s.ns_extract + s.ns_flush);
        println!(
            "  Records/s (WARC/WET accepted+filtered): {:.3}",
            s.docs_seen as f64 / secs
        );
        println!(
            "  Body bytes (including early skips): {}",
            s.raw_bytes_processed
        );
        println!(
            "  Body MB/s (uncompressed):     {:.3}",
            s.raw_bytes_processed as f64 / 1e6 / secs
        );
        println!(
            "  Query-visible pages/s (including seal/publish): {:.3}",
            s.docs_indexed as f64 / query_visible_duration.as_secs_f64().max(1e-9)
        );
        println!(
            "  Query-visible wall seconds: {:.6}",
            query_visible_duration.as_secs_f64()
        );
        println!("  Read time is summed across workers; total time is ingest wall time (excludes seal/publish).");
        println!("  Stage ms: read(gunzip+WARC parse)={:.3} filter+dedupe={:.3} extract+simhash={:.3} index_write(bm25+commit)={:.3} seal+publish={:.3}",
            ms(ns_read), ms(filter_dedupe), ms(s.ns_extract), ms(s.ns_flush), seal_duration.as_secs_f64() * 1e3);
    }

    ExitCode::from(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;

    use iotadb::corpus_ingest::ingest_records;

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
                            if let Some(v) =
                                line.to_ascii_lowercase().strip_prefix("content-length:")
                            {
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

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(bytes).unwrap();
        enc.finish().unwrap()
    }

    fn container_record(kind: &str, url: &str, body: &str) -> Vec<u8> {
        format!("WARC/1.0\r\nWARC-Type: {kind}\r\nWARC-Target-URI: {url}\r\nContent-Length: {}\r\n\r\n{body}\r\n\r\n", body.len()).into_bytes()
    }

    #[test]
    fn parallel_mixed_files_preserve_every_doc_and_serial_search_results() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let inputs = [
            ("a.warc.wet.gz", gzip(&container_record("conversion", "https://one.au/", "Cyclone coastal evacuation emergency shelters"))),
            ("b.warc.gz", gzip(&container_record("response", "https://two.au/", "HTTP/1.1 200 OK\r\n\r\n<title>Solar</title><p>Photovoltaic renewable energy battery technology</p>"))),
            ("c.jsonl", b"{\"url\":\"https://three.au/\",\"text\":\"Quantum superconducting microwave entanglement laboratory\"}\n".to_vec()),
            ("d.jsonl.gz", gzip(b"{\"url\":\"https://four.au/\",\"text\":\"Archaeology ancient pottery excavation historical settlement\"}\n")),
        ];
        let paths: Vec<_> = inputs
            .iter()
            .map(|(name, bytes)| {
                let path = dir.path().join(name);
                std::fs::write(&path, bytes).unwrap();
                path.to_str().unwrap().to_string()
            })
            .collect();
        let ingest = |workers| {
            let mut ing = StreamingIngester::new(
                IngestConfig {
                    tld: Some(".au".into()),
                    ..IngestConfig::default()
                },
                2,
                None,
                None,
            );
            ingest_inputs(&paths, None, workers, &mut ing).unwrap();
            ing.finish()
        };
        let serial = ingest(1);
        let two_workers = ingest(2);
        for r in &serial.shard_refs {
            assert_eq!(serial.lake.resolve_ref(r), two_workers.lake.resolve_ref(r));
        }
        let parallel = ingest(4);
        assert_eq!(parallel.stats.docs_indexed, 4);
        assert_eq!(parallel.stats.docs_seen, 4);
        assert_eq!(parallel.stats.docs_extract_panicked, 0);
        for r in &serial.shard_refs {
            assert_eq!(serial.lake.resolve_ref(r), parallel.lake.resolve_ref(r));
        }
        for query in ["cyclone", "photovoltaic", "quantum", "archaeology"] {
            let hits = iotadb::corpus_ingest::search_sharded_lake(
                &parallel.lake,
                "crawl_shard",
                query,
                10,
                None,
            )
            .unwrap();
            assert_eq!(hits.len(), 1, "{query}");
            assert_eq!(
                hits,
                iotadb::corpus_ingest::search_sharded_lake(
                    &serial.lake,
                    "crawl_shard",
                    query,
                    10,
                    None
                )
                .unwrap()
            );
        }
    }

    #[test]
    fn max_docs_counts_only_the_consumed_prefix_but_validates_the_tail() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let mut bytes =
            container_record("conversion", "https://foreign.com/before", "Foreign before");
        bytes.extend(container_record(
            "conversion",
            "https://one.au/",
            "Cyclone emergency warning",
        ));
        bytes.extend(container_record(
            "conversion",
            "https://foreign.com/after",
            "Foreign after",
        ));
        bytes.extend(container_record(
            "conversion",
            "https://two.au/",
            "Quantum entanglement laboratory",
        ));
        let path = dir.path().join("prefix.warc.wet.gz");
        std::fs::write(&path, gzip(&bytes)).unwrap();
        let mut ing = StreamingIngester::new(
            IngestConfig {
                tld: Some(".au".into()),
                ..IngestConfig::default()
            },
            10,
            Some(1),
            None,
        );
        ingest_inputs(&[path.to_str().unwrap().into()], None, 1, &mut ing).unwrap();
        assert_eq!(ing.stats.docs_indexed, 1);
        assert_eq!(ing.stats.docs_seen, 2);
        assert_eq!(ing.stats.docs_tld_filtered, 1);
    }

    /// Run explicitly against a release CLI's real-WET output, never counted as synthetic coverage.
    #[test]
    #[ignore = "requires IOTADB_WET_BENCH_DIR from the real Common Crawl benchmark"]
    fn real_wet_benchmark_search_and_zero_html() {
        let dir = std::env::var("IOTADB_WET_BENCH_DIR").unwrap();
        let lake = iotadb::load_from_dir(64, 256, 1024, Path::new(&dir))
            .unwrap()
            .unwrap();
        let hits =
            iotadb::corpus_ingest::search_sharded_lake(&lake, "crawl_shard", "australia", 5, None)
                .unwrap();
        assert!(!hits.is_empty());
        for hit in &hits {
            println!("REAL_WET_HIT {} {}", hit.canonical_url, hit.title);
            assert!(iotadb::corpus_ingest::canonicalize_url(&hit.canonical_url)
                .unwrap()
                .1
                .ends_with(".au"));
            assert!(!hit.warc_record_id.is_empty());
        }
        fn scan(dir: &Path) -> usize {
            let mut count = 0;
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    count += scan(&path);
                } else {
                    let bytes = std::fs::read(&path).unwrap();
                    let text = String::from_utf8_lossy(&bytes);
                    count += ["<html", "<body", "<script"]
                        .iter()
                        .map(|p| text.matches(p).count())
                        .sum::<usize>();
                }
            }
            count
        }
        let html = scan(Path::new(&dir));
        println!(
            "REAL_WET_SEARCH_HITS={} RAW_HTML_MARKERS={html}",
            hits.len()
        );
        assert_eq!(html, 0);
    }

    #[test]
    fn corrupt_or_truncated_wet_gzip_exits_nonzero_even_after_max_docs() {
        let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let good = gzip(&container_record(
            "conversion",
            "https://one.au/",
            "Cyclone emergency warning",
        ));
        let good_path = dir.path().join("good.warc.wet.gz");
        std::fs::write(&good_path, &good).unwrap();
        for corrupt in [false, true] {
            let mut bad = good.clone();
            if corrupt {
                let end = bad.len() - 8;
                bad[end] ^= 0xff;
            } else {
                bad.truncate(bad.len() - 5);
            }
            let path = dir.path().join("bad.warc.wet.gz");
            std::fs::write(&path, bad).unwrap();
            for workers in [1, 4] {
                let out = dir.path().join(format!("lake-{corrupt}-{workers}"));
                let args = vec![
                    "--input".into(),
                    good_path.to_str().unwrap().into(),
                    path.to_str().unwrap().into(),
                    "--format".into(),
                    "wet".into(),
                    "--workers".into(),
                    workers.to_string(),
                    "--max-docs".into(),
                    "1".into(),
                    "--out-dir".into(),
                    out.to_str().unwrap().into(),
                ];
                assert_eq!(run(args), ExitCode::from(2));
                assert!(
                    !out.exists(),
                    "a failed stream must not seal a partial lake"
                );
            }
        }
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
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(".test-data")
            .join(format!("ingest-keytest-{}", std::process::id()));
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

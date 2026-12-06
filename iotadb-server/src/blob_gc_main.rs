//! `iotadb-blob-gc <data dir> [--dry-run] [--throttle-us N]`: offline mark-sweep garbage collection of the blob store under
//! `<data dir>/blob/` (item 202 PR-B).
//!
//! It takes the store's `refs.lock`, so it REFUSES (exit 1) while an `iotadb-server` has the directory open: stop the server
//! first. It removes only chunk and manifest files no name reaches, and it aborts with nothing removed when a live manifest
//! cannot be read. Killing it at any point leaves a store in which every name still reads; run it again to finish.
//! Output is `key=value` lines. Exit 0 = done, 1 = refused or failed, 2 = usage.

use iotadb::blob::{BlobStore, GcOptions, DEFAULT_CHUNK_PARAMS};
use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next().filter(|a| !a.starts_with("--")) else {
        eprintln!("usage: iotadb-blob-gc <data dir> [--dry-run] [--throttle-us N]");
        std::process::exit(2);
    };
    let mut opts = GcOptions::default();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--throttle-us" => match args.next().and_then(|v| v.parse::<u64>().ok()) {
                Some(us) => opts.throttle = Some(Duration::from_micros(us)),
                None => {
                    eprintln!("--throttle-us needs a number of microseconds");
                    std::process::exit(2);
                }
            },
            other => {
                eprintln!("unknown argument {other}");
                std::process::exit(2);
            }
        }
    }
    let path = std::path::Path::new(&dir);
    if !path.join("blob").is_dir() {
        eprintln!("iotadb-blob-gc: {dir} has no blob/ directory; nothing to collect");
        std::process::exit(1);
    }
    let store = match BlobStore::open(path, DEFAULT_CHUNK_PARAMS) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("iotadb-blob-gc: cannot open the blob store in {dir} (is a server running on it?): {e}");
            std::process::exit(1);
        }
    };
    match store.gc(opts) {
        Ok(r) => {
            println!("dry_run={}", r.dry_run);
            println!("live_blobs={}", r.live_blobs);
            println!("live_manifests={}", r.live_manifests);
            println!("live_chunks={}", r.live_chunks);
            println!("missing_live_chunks={}", r.missing_live_chunks);
            println!("removed_chunks={}", r.removed_chunks);
            println!("removed_chunk_bytes={}", r.removed_chunk_bytes);
            println!("removed_manifests={}", r.removed_manifests);
            println!("removed_tmp={}", r.removed_tmp);
            println!("foreign_files={}", r.foreign_files);
        }
        Err(e) => {
            eprintln!("iotadb-blob-gc: {e}");
            std::process::exit(1);
        }
    }
}

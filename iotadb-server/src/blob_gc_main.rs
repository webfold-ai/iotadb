//! `iotadb-blob-gc <data dir> [options]`: offline mark-sweep garbage collection of the blob store under `<data dir>/blob/`
//! (item 202 PR-B).
//!
//! Options: `--dry-run` (plan and report, remove nothing, take no write lock), `--list` (print every file planned for removal),
//! `--throttle-us N` (sleep after each removal), `--expect-removed N` (the number a dry run printed as `would_remove`/`removed`;
//! required when the plan removes more than half of the files), `--allow-empty` (collect although the journal names no blob while
//! files exist: a deliberate wipe), `--accept-torn-tail` (collect although the journal's last record was lost).
//!
//! It never creates or truncates `refs.log`. A real run takes the store's exclusive lock, so it REFUSES (exit 1) while an
//! `iotadb-server` has the directory open: stop the server first. It removes only regular files named as 64 hex that no name
//! reaches (and stranded temp files of the exact temp pattern); symlinks are left alone. It aborts with nothing removed when a live
//! manifest cannot be read, when the journal names nothing but files exist, when the journal lost its tail, or when the plan is
//! larger than half the files and `--expect-removed` does not match. Killing it at any point leaves every name readable; run it
//! again to finish. Output is `key=value` lines. Exit 0 = done, 1 = refused or failed, 2 = usage.

use iotadb::blob::{gc_offline, GcOptions};
use std::time::Duration;

fn usage() -> ! {
    eprintln!("usage: iotadb-blob-gc <data dir> [--dry-run] [--list] [--throttle-us N] [--expect-removed N] [--allow-empty] [--accept-torn-tail]");
    std::process::exit(2);
}

fn number(v: Option<String>, flag: &str) -> u64 {
    v.and_then(|v| v.parse::<u64>().ok()).unwrap_or_else(|| {
        eprintln!("{flag} needs a number");
        std::process::exit(2)
    })
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(dir) = args.next().filter(|a| !a.starts_with("--")) else {
        usage()
    };
    let mut opts = GcOptions::default();
    while let Some(a) = args.next() {
        match a.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--list" => opts.list = true,
            "--allow-empty" => opts.allow_empty = true,
            "--accept-torn-tail" => opts.accept_torn_tail = true,
            "--throttle-us" => {
                opts.throttle = Some(Duration::from_micros(number(args.next(), "--throttle-us")))
            }
            "--expect-removed" => {
                opts.expect_removed = Some(number(args.next(), "--expect-removed") as usize)
            }
            other => {
                eprintln!("unknown argument {other}");
                usage()
            }
        }
    }
    match gc_offline(std::path::Path::new(&dir), &opts) {
        Ok(r) => {
            println!("dry_run={}", r.dry_run);
            println!("live_blobs={}", r.live_blobs);
            println!("live_manifests={}", r.live_manifests);
            println!("live_chunks={}", r.live_chunks);
            println!("missing_live_chunks={}", r.missing_live_chunks);
            println!("files_seen={}", r.files_seen);
            println!(
                "{}={}",
                if r.dry_run { "would_remove" } else { "removed" },
                r.planned_total()
            );
            println!("removed_chunks={}", r.removed_chunks);
            println!("removed_chunk_bytes={}", r.removed_chunk_bytes);
            println!("removed_manifests={}", r.removed_manifests);
            println!("removed_tmp={}", r.removed_tmp);
            println!("foreign_files={}", r.foreign_files);
            for p in &r.list {
                println!("{} {p}", if r.dry_run { "would_remove" } else { "remove" });
            }
        }
        Err(e) => {
            eprintln!("iotadb-blob-gc: {e}");
            std::process::exit(1);
        }
    }
}

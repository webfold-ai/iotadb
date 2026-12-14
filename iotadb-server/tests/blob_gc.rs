//! Garbage collection of the blob store through the REAL binaries (`iotadb-server` and `iotadb-blob-gc`): aborted and refused uploads'
//! chunks are reclaimed, a chunk a live blob needs is never removed, a collection killed with SIGKILL mid-way leaves a store in which
//! every blob still reads (and a second run finishes), a running server keeps the collector out, and the `mutant_*` rows (built with
//! `--features mutants`) switch one defect on in the collector and assert the violation IS observed.

mod common;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use iotadb::blob::{BlobStore, DEFAULT_CHUNK_PARAMS};
use sha2::{Digest, Sha256};

const P: iotadb::blob::ChunkParams = iotadb::blob::ChunkParams {
    min: 1024,
    avg: 4096,
    max: 16 * 1024,
};

fn free_port() -> u16 {
    common::free_port()
}

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".test-data")
        .join(format!("blob-gc-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn data(seed: u64, n: usize) -> Vec<u8> {
    let mut s = seed;
    let mut out = Vec::with_capacity(n + 8);
    while out.len() < n {
        s = s.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        out.extend_from_slice(&(z ^ (z >> 31)).to_le_bytes());
    }
    out.truncate(n);
    out
}

fn sha(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |rd| {
        rd.flatten()
            .map(|e| {
                if e.path().is_dir() {
                    count_files(&e.path())
                } else {
                    1
                }
            })
            .sum()
    })
}

fn chunk_names(dir: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Ok(buckets) = std::fs::read_dir(dir.join("blob").join("chunks")) {
        for b in buckets.flatten() {
            for f in std::fs::read_dir(b.path()).unwrap().flatten() {
                out.insert(format!(
                    "{}{}",
                    b.file_name().to_string_lossy(),
                    f.file_name().to_string_lossy()
                ));
            }
        }
    }
    out
}

/// The BLAKE3 names of the chunks the store's chunker cuts `blobs` into (what a correct collection must leave).
fn live_hashes(blobs: &[&[u8]]) -> BTreeSet<String> {
    blobs
        .iter()
        .flat_map(|b| {
            iotadb::chunk(b, P.min, P.avg, P.max)
                .into_iter()
                .map(|c| wirefold::crypto::to_hex(&wirefold::crypto::blake3(c)))
        })
        .collect()
}

fn put_direct(s: &BlobStore, name: &str, body: &[u8]) {
    let mut up = s.begin_upload(name, &sha(body)).unwrap();
    for p in body.chunks(9000) {
        up.write(p).unwrap();
    }
    up.finish().unwrap();
}

fn read_direct(s: &BlobStore, name: &str, len: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    s.read_range(name, 0, len as u64 - 1, &mut |b| {
        out.extend_from_slice(b);
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    Ok(out)
}

struct Gc {
    status: Option<i32>,
    out: String,
    err: String,
}

fn gc_command(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-blob-gc"));
    cmd.arg(dir)
        .args(args)
        .env_clear()
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    cmd
}

fn run_gc(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Gc {
    let o = gc_command(dir, args, env).output().unwrap();
    Gc {
        status: o.status.code(),
        out: String::from_utf8_lossy(&o.stdout).to_string(),
        err: String::from_utf8_lossy(&o.stderr).to_string(),
    }
}

fn field(out: &str, key: &str) -> u64 {
    out.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")))
        .unwrap_or_else(|| panic!("no {key} in {out}"))
        .parse()
        .unwrap()
}

/// A collection the way an operator runs one that removes a lot: a dry run, then the real run with the dry run's number.
fn run_gc_reviewed(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> Gc {
    let mut dry_args = vec!["--dry-run"];
    dry_args.extend_from_slice(args);
    let dry = run_gc(dir, &dry_args, env);
    if dry.status != Some(0) {
        return dry;
    }
    let n = field(&dry.out, "would_remove").to_string();
    let mut real = args.to_vec();
    real.extend_from_slice(&["--expect-removed", &n]);
    run_gc(dir, &real, env)
}

// ── a real server, for the flows that need one ──────────────────────────────────────────────────────────────────────────

struct Server {
    child: Child,
    port: u16,
}

impl Server {
    fn start(dir: &Path, port: u16) -> Server {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.args([
            free_port().to_string(),
            free_port().to_string(),
            free_port().to_string(),
        ])
        .env_clear()
        .env("IOTADB_DATA_DIR", dir)
        .env("IOTADB_BLOB_PORT", port.to_string())
        .env("IOTADB_BLOB_CHUNK", "1024,4096,16384")
        .env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        let mut child = cmd.spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            if let Some(st) = child.try_wait().unwrap() {
                panic!("server exited early: {st}");
            }
            assert!(Instant::now() < deadline, "no listener");
            std::thread::sleep(Duration::from_millis(50));
        }
        Server { child, port }
    }
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn http(
    port: u16,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut head = format!("{method} {target} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if method == "PUT" {
        head.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    s.write_all(format!("{head}\r\n").as_bytes()).unwrap();
    s.write_all(body).unwrap();
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let status: u16 = line.split(' ').nth(1).unwrap().parse().unwrap();
    let mut len = 0usize;
    loop {
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        let l = l.trim_end().to_ascii_lowercase();
        if l.is_empty() {
            break;
        }
        if let Some(v) = l.strip_prefix("content-length:") {
            len = v.trim().parse().unwrap();
        }
    }
    let mut b = vec![
        0u8;
        if method == "HEAD" || status == 204 {
            0
        } else {
            len
        }
    ];
    r.read_exact(&mut b).unwrap();
    (status, b)
}

#[test]
fn gc_reclaims_aborted_refused_and_deleted_uploads_and_never_a_live_chunk() {
    let dir = scratch("flow");
    let port = free_port();
    let a = data(1, 300_000);
    let mut b = a.clone();
    b[150_000] ^= 1; // shares most chunks with `a`
    let gone = data(3, 200_000);
    let big = data(4, 400_000);
    let srv = Server::start(&dir, port);
    for (name, body) in [("live/a", &a), ("live/b", &b), ("gone", &gone)] {
        assert_eq!(
            http(
                port,
                "PUT",
                &format!("/blob/{name}"),
                &[("x-content-sha256", &sha(body))],
                body
            )
            .0,
            201
        );
    }
    assert_eq!(http(port, "DELETE", "/blob/gone", &[], b"").0, 204);
    assert_eq!(
        http(
            port,
            "PUT",
            "/blob/refused",
            &[("x-content-sha256", &sha(b"not it"))],
            &data(5, 100_000)
        )
        .0,
        422
    );
    // an upload killed mid-body
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(format!("PUT /blob/aborted HTTP/1.1\r\nhost: x\r\nx-content-sha256: {}\r\ncontent-length: {}\r\n\r\n", sha(&big), big.len()).as_bytes()).unwrap();
    s.write_all(&big[..250_000]).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let garbage_before = chunk_names(&dir).len();
    srv.kill();
    drop(s);
    let live = live_hashes(&[&a, &b]);
    assert!(
        garbage_before > live.len(),
        "the flow left garbage behind ({garbage_before} files, {} live)",
        live.len()
    );
    let before = count_files(&dir.join("blob"));
    // a dry run reports and removes nothing
    let dry = run_gc(&dir, &["--dry-run"], &[]);
    assert_eq!(dry.status, Some(0), "{}", dry.err);
    assert!(field(&dry.out, "removed_chunks") > 0);
    assert_eq!(count_files(&dir.join("blob")), before);
    // the real run
    let g = run_gc_reviewed(&dir, &[], &[]);
    assert_eq!(g.status, Some(0), "{}", g.err);
    assert_eq!(
        (
            field(&g.out, "live_blobs"),
            field(&g.out, "missing_live_chunks")
        ),
        (2, 0)
    );
    assert_eq!(chunk_names(&dir), live, "exactly the live chunks remain: the aborted, refused and deleted uploads' chunks are gone, no live chunk is");
    // restart: both live blobs read byte-equal, the others are not there
    let srv = Server::start(&dir, port);
    assert_eq!(http(port, "GET", "/blob/live/a", &[], b"").1, a);
    assert_eq!(http(port, "GET", "/blob/live/b", &[], b"").1, b);
    for n in ["gone", "refused", "aborted"] {
        assert_eq!(
            http(port, "HEAD", &format!("/blob/{n}"), &[], b"").0,
            404,
            "{n}"
        );
    }
    // a running server keeps the collector out (control: the same command succeeded while it was stopped)
    let dry_beside = run_gc(&dir, &["--dry-run"], &[]);
    assert_eq!(
        dry_beside.status,
        Some(1),
        "a dry run beside a running server is refused too (shared lock): {}",
        dry_beside.out
    );
    let refused = run_gc(&dir, &[], &[]);
    assert_eq!(
        refused.status,
        Some(1),
        "the collector must not run beside a live server: {}",
        refused.out
    );
    assert!(
        refused.err.contains("another process") || refused.err.contains("running"),
        "{}",
        refused.err
    );
    assert_eq!(http(port, "GET", "/blob/live/a", &[], b"").1, a);
    srv.kill();
    // the store accepts new pushes after a collection
    let srv = Server::start(&dir, port);
    let fresh = data(9, 50_000);
    assert_eq!(
        http(
            port,
            "PUT",
            "/blob/after-gc",
            &[("x-content-sha256", &sha(&fresh))],
            &fresh
        )
        .0,
        201
    );
    srv.kill();
}

#[test]
fn a_collection_killed_with_sigkill_midway_leaves_every_blob_readable_and_a_rerun_finishes() {
    let dir = scratch("kill");
    let blobs: Vec<(String, Vec<u8>)> = (0..3)
        .map(|i| (format!("live/{i}"), data(100 + i, 400_000)))
        .collect();
    {
        let s = BlobStore::open(&dir, P).unwrap();
        for (n, b) in &blobs {
            put_direct(&s, n, b);
        }
    }
    let live = live_hashes(&blobs.iter().map(|(_, b)| b.as_slice()).collect::<Vec<_>>());
    // 30 000 garbage chunk files with valid names (the collector decides by name, not content)
    let garbage = 30_000usize;
    for i in 0..garbage {
        let h = sha(&(i as u64).to_le_bytes());
        let bucket = dir.join("blob").join("chunks").join(&h[..2]);
        std::fs::create_dir_all(&bucket).unwrap();
        std::fs::write(bucket.join(&h[2..]), b"garbage").unwrap();
    }
    let total = chunk_names(&dir).len();
    assert_eq!(total, live.len() + garbage);
    let dry = run_gc(&dir, &["--dry-run"], &[]);
    assert_eq!(dry.status, Some(0), "{}", dry.err);
    let planned = field(&dry.out, "would_remove").to_string();
    let mut child = gc_command(
        &dir,
        &["--throttle-us", "300", "--expect-removed", &planned],
        &[],
    )
    .spawn()
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let now = chunk_names(&dir).len();
        if now <= total - 3000 {
            break;
        }
        assert!(
            child.try_wait().unwrap().is_none() || now < total,
            "the collector ended before it removed anything"
        );
        assert!(
            Instant::now() < deadline,
            "the collector never started removing"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    child.kill().unwrap(); // SIGKILL mid-sweep
    child.wait().unwrap();
    let left = chunk_names(&dir);
    assert!(
        left.len() > live.len() && left.len() < total,
        "killed mid-way: {} of {total} remain, {} live",
        left.len(),
        live.len()
    );
    assert!(
        live.is_subset(&left),
        "a live chunk was removed by the interrupted run"
    );
    {
        let s = BlobStore::open(&dir, P).unwrap();
        for (n, b) in &blobs {
            assert_eq!(
                read_direct(&s, n, b.len()).unwrap(),
                *b,
                "{n} reads after the kill"
            );
        }
    }
    let g = run_gc_reviewed(&dir, &[], &[]);
    assert_eq!(g.status, Some(0), "{}", g.err);
    assert_eq!(chunk_names(&dir), live, "the rerun finished the job");
    let s = BlobStore::open(&dir, P).unwrap();
    for (n, b) in &blobs {
        assert_eq!(read_direct(&s, n, b.len()).unwrap(), *b);
    }
}

#[test]
fn a_live_blob_with_an_unreadable_manifest_stops_the_collection_with_nothing_removed() {
    let dir = scratch("unreadable");
    let (a, b) = (data(7, 80_000), data(8, 80_000));
    let manifest;
    {
        let s = BlobStore::open(&dir, P).unwrap();
        put_direct(&s, "a", &a);
        put_direct(&s, "b", &b);
        manifest = s.stat("a").unwrap().manifest;
    }
    std::fs::remove_file(
        dir.join("blob")
            .join("manifests")
            .join(&manifest[..2])
            .join(&manifest[2..]),
    )
    .unwrap();
    let before = chunk_names(&dir);
    let g = run_gc(&dir, &[], &[]);
    assert_eq!(g.status, Some(1), "{}", g.out);
    assert!(g.err.contains("nothing removed"), "{}", g.err);
    assert_eq!(chunk_names(&dir), before, "nothing was removed");
    // control: the same store with the manifest intact collects fine
    let dir2 = scratch("readable");
    let s = BlobStore::open(&dir2, P).unwrap();
    put_direct(&s, "a", &a);
    drop(s);
    assert_eq!(run_gc(&dir2, &[], &[]).status, Some(0));
}

#[test]
fn the_collector_refuses_a_directory_with_no_blob_store_and_bad_arguments() {
    let dir = scratch("empty");
    assert_eq!(run_gc(&dir, &[], &[]).status, Some(1));
    assert_eq!(run_gc(&dir, &["--bogus"], &[]).status, Some(2));
    assert_eq!(run_gc(&dir, &["--throttle-us", "x"], &[]).status, Some(2));
    assert_eq!(
        gc_command(&dir, &[], &[])
            .env_clear()
            .output()
            .map(|_| ())
            .is_ok(),
        true
    );
}

// ── mutants: one defect switched on in the collector, the violation must be OBSERVED ────────────────────────────────────

#[cfg(feature = "mutants")]
fn store_with_garbage(tag: &str) -> (PathBuf, Vec<u8>) {
    let dir = scratch(tag);
    let a = data(11, 200_000);
    let s = BlobStore::open(&dir, P).unwrap();
    put_direct(&s, "live", &a);
    put_direct(&s, "dead", &data(12, 200_000));
    s.delete("dead").unwrap();
    (dir, a)
}

#[cfg(feature = "mutants")]
#[test]
fn mutant_gc_sweep_live_destroys_a_live_blob() {
    let (dir, a) = store_with_garbage("mut-sweep-live");
    let g = run_gc_reviewed(&dir, &[], &[("IOTADB_MUTANT", "blob-gc-sweep-live")]);
    assert_eq!(g.status, Some(0), "{}", g.err);
    let s = BlobStore::open(&dir, P).unwrap();
    assert!(
        read_direct(&s, "live", a.len()).is_err(),
        "the mutant did not apply: the live blob still reads"
    );
}

#[cfg(feature = "mutants")]
#[test]
fn mutant_gc_no_sweep_leaves_the_garbage() {
    let (dir, a) = store_with_garbage("mut-no-sweep");
    let g = run_gc_reviewed(&dir, &[], &[("IOTADB_MUTANT", "blob-gc-no-sweep")]);
    assert_eq!(g.status, Some(0), "{}", g.err);
    assert!(
        chunk_names(&dir).len() > live_hashes(&[&a]).len(),
        "the mutant did not apply: the garbage was reclaimed"
    );
}

#[cfg(feature = "mutants")]
#[test]
fn mutant_gc_ignore_unreadable_removes_files_it_cannot_justify() {
    let (dir, a) = store_with_garbage("mut-ignore");
    let m = BlobStore::open(&dir, P)
        .unwrap()
        .stat("live")
        .unwrap()
        .manifest;
    std::fs::remove_file(
        dir.join("blob")
            .join("manifests")
            .join(&m[..2])
            .join(&m[2..]),
    )
    .unwrap();
    let before = chunk_names(&dir).len();
    let g = run_gc_reviewed(&dir, &[], &[("IOTADB_MUTANT", "blob-gc-ignore-unreadable")]);
    assert_eq!(
        g.status,
        Some(0),
        "the mutant did not apply: the real collector exits 1 here ({})",
        g.err
    );
    assert!(
        chunk_names(&dir).len() < before && !live_hashes(&[&a]).is_subset(&chunk_names(&dir)),
        "the violation: live chunks were removed"
    );
}

// ── review rows: refusals, read-only dry runs, symlinks, the temp-file rule, the listing ───────────────────────────────────

/// `live` live blobs and `dead` deleted ones (bigger), through the engine; returns the live bodies.
fn make_store(dir: &Path, live: usize, dead: usize) -> Vec<Vec<u8>> {
    let s = BlobStore::open(dir, P).unwrap();
    let bodies: Vec<Vec<u8>> = (0..live).map(|i| data(500 + i as u64, 20_000)).collect();
    for (i, b) in bodies.iter().enumerate() {
        put_direct(&s, &format!("live/{i}"), b);
    }
    for i in 0..dead {
        put_direct(&s, &format!("dead/{i}"), &data(600 + i as u64, 80_000));
        s.delete(&format!("dead/{i}")).unwrap();
    }
    bodies
}

fn tree(dir: &Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, p: &Path, out: &mut std::collections::BTreeMap<String, Vec<u8>>) {
        if let Ok(rd) = std::fs::read_dir(p) {
            for e in rd.flatten() {
                let ft = e.file_type().unwrap();
                if ft.is_dir() {
                    walk(base, &e.path(), out);
                } else {
                    out.insert(
                        e.path().strip_prefix(base).unwrap().display().to_string(),
                        if ft.is_symlink() {
                            b"<symlink>".to_vec()
                        } else {
                            std::fs::read(e.path()).unwrap_or_default()
                        },
                    );
                }
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

#[test]
fn gc_refuses_a_lost_or_emptied_journal_and_a_lost_tail_and_a_big_plan() {
    let dir = scratch("gates");
    make_store(&dir, 3, 4);
    let blob = dir.join("blob");
    let log = blob.join("refs.log");
    // (a) refs.log deleted: exit 1, nothing removed, refs.log not created (dry run and real run)
    std::fs::remove_file(&log).unwrap();
    let after_delete = tree(&blob);
    for args in [&["--dry-run"][..], &[][..]] {
        let g = run_gc(&dir, args, &[]);
        assert_eq!(
            g.status,
            Some(1),
            "refs.log deleted, args {args:?}: {}",
            g.out
        );
        assert!(
            g.err.contains("names no blob") && g.err.contains("--allow-empty"),
            "{}",
            g.err
        );
        assert_eq!(
            tree(&blob),
            after_delete,
            "nothing removed, nothing created ({args:?})"
        );
        assert!(
            !log.exists(),
            "refs.log must not be created by the collector"
        );
    }
    // (a2) refs.log present and empty
    std::fs::write(&log, b"").unwrap();
    let g = run_gc(&dir, &[], &[]);
    assert_eq!(g.status, Some(1), "{}", g.out);
    assert!(
        !chunk_names(&dir).is_empty(),
        "an emptied journal removed nothing"
    );
    // (a3) the deliberate wipe: --allow-empty, with the dry run's number
    let wipe = run_gc_reviewed(&dir, &["--allow-empty"], &[]);
    assert_eq!(wipe.status, Some(0), "{}", wipe.err);
    assert!(
        chunk_names(&dir).is_empty(),
        "--allow-empty is the explicit way to wipe"
    );
    // (b) a lost journal tail
    std::fs::remove_dir_all(&blob).unwrap();
    make_store(&dir, 3, 4);
    let mut cut = std::fs::read(&log).unwrap();
    cut.truncate(cut.len() - 20);
    std::fs::write(&log, &cut).unwrap();
    let torn_tree = tree(&blob);
    for args in [&["--dry-run"][..], &[][..]] {
        let g = run_gc(&dir, args, &[]);
        assert_eq!(g.status, Some(1), "{args:?}: {}", g.out);
        assert!(
            g.err.contains("not a whole record") && g.err.contains("--accept-torn-tail"),
            "{}",
            g.err
        );
        assert_eq!(
            tree(&blob),
            torn_tree,
            "the torn tail is not truncated, nothing removed ({args:?})"
        );
    }
    let ok = run_gc_reviewed(&dir, &["--accept-torn-tail"], &[]);
    assert_eq!(ok.status, Some(0), "{}", ok.err);
    // (b2) a refs.log.torn.* copy left by a server start that dropped a record
    std::fs::remove_dir_all(&blob).unwrap();
    make_store(&dir, 3, 4);
    std::fs::write(blob.join("refs.log.torn.154"), b"dropped").unwrap();
    let g = run_gc(&dir, &["--dry-run"], &[]);
    assert_eq!(g.status, Some(1), "{}", g.out);
    assert!(g.err.contains("refs.log.torn"), "{}", g.err);
    assert_eq!(
        run_gc_reviewed(&dir, &["--accept-torn-tail"], &[]).status,
        Some(0)
    );
    // (c) a plan over half the files needs the dry run's number
    std::fs::remove_dir_all(&blob).unwrap();
    let live = make_store(&dir, 2, 4);
    let before = chunk_names(&dir);
    let dry = run_gc(&dir, &["--dry-run"], &[]);
    let n = field(&dry.out, "would_remove") as usize;
    assert!(
        n * 2 > field(&dry.out, "files_seen") as usize,
        "the store must be one where the plan is over half: {}",
        dry.out
    );
    let g = run_gc(&dir, &[], &[]);
    assert_eq!(g.status, Some(1), "{}", g.out);
    assert!(
        g.err.contains("more than half") && g.err.contains(&format!("--expect-removed {n}")),
        "{}",
        g.err
    );
    for wrong in [0usize, n - 1, n + 1] {
        let g = run_gc(&dir, &["--expect-removed", &wrong.to_string()], &[]);
        assert_eq!(g.status, Some(1), "expect {wrong}: {}", g.out);
        assert_eq!(chunk_names(&dir), before, "a wrong number removes nothing");
    }
    let g = run_gc(&dir, &["--expect-removed", &n.to_string()], &[]);
    assert_eq!(g.status, Some(0), "{}", g.err);
    assert_eq!(
        chunk_names(&dir),
        live_hashes(&live.iter().map(Vec::as_slice).collect::<Vec<_>>())
    );
}

#[test]
fn gc_lists_what_it_would_remove_and_leaves_symlinks_and_foreign_files_alone() {
    let dir = scratch("listing");
    let live = make_store(&dir, 2, 1);
    let blob = dir.join("blob");
    let outside = scratch("listing-outside");
    std::fs::create_dir_all(outside.join("bucket")).unwrap();
    let victim = outside.join("bucket").join("ab".repeat(31)); // a 62-hex file outside the store
    std::fs::write(&victim, b"not yours").unwrap();
    std::os::unix::fs::symlink(outside.join("bucket"), blob.join("chunks").join("ee")).unwrap();
    let real_bucket = std::fs::read_dir(blob.join("chunks"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir() && !p.is_symlink())
        .unwrap();
    let victim2 = outside.join("cd".repeat(31));
    std::fs::write(&victim2, b"not yours either").unwrap();
    std::os::unix::fs::symlink(&victim2, real_bucket.join("ef".repeat(31))).unwrap();
    let foreign = real_bucket.join("operator-note.tmp.keep");
    std::fs::write(&foreign, b"x").unwrap();
    let ours = real_bucket.join(format!("{}.tmp.77.8", "12".repeat(31)));
    std::fs::write(&ours, b"half a chunk").unwrap();
    let before = tree(&blob);
    let dry = run_gc(&dir, &["--dry-run", "--list"], &[]);
    assert_eq!(dry.status, Some(0), "{}", dry.err);
    let n = field(&dry.out, "would_remove") as usize;
    let listed: Vec<&str> = dry
        .out
        .lines()
        .filter_map(|l| l.strip_prefix("would_remove "))
        .collect();
    assert_eq!(
        listed.len(),
        n,
        "--list names every file the dry run counts"
    );
    assert!(
        listed
            .iter()
            .any(|p| p.ends_with(&format!("{}.tmp.77.8", "12".repeat(31)))),
        "the stranded temp file is listed"
    );
    assert!(
        listed.iter().all(|p| !p.contains("operator-note")
            && !p.starts_with("chunks/ee/")
            && !p.contains(&"ef".repeat(31))),
        "{listed:?}"
    );
    assert_eq!(tree(&blob), before, "a dry run changes nothing");
    let g = run_gc_reviewed(&dir, &[], &[]);
    assert_eq!(g.status, Some(0), "{}", g.err);
    assert!(
        victim.exists() && victim2.exists(),
        "files outside the store survive: gc does not follow symlinks"
    );
    assert!(
        foreign.exists(),
        "a file that merely contains .tmp. is not ours"
    );
    assert!(!ours.exists(), "the exact temp-file pattern is cleaned up");
    assert!(
        real_bucket.join("ef".repeat(31)).symlink_metadata().is_ok(),
        "the symlink itself is left alone"
    );
    assert!(
        blob.join("chunks").join("ee").symlink_metadata().is_ok(),
        "the symlinked bucket is left alone"
    );
    let s = BlobStore::open(&dir, P).unwrap();
    for (i, b) in live.iter().enumerate() {
        assert_eq!(
            read_direct(&s, &format!("live/{i}"), b.len()).unwrap(),
            *b,
            "live/{i} still reads"
        );
    }
}

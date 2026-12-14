//! The blob face acceptance MEASUREMENT (item 202/204a): a large blob through the real server process with the DEFAULT blob
//! chunking (256 KiB / 1 MiB / 4 MiB), reporting wall time, the server's peak RSS and what each operation did.
//! `#[ignore]`: it is a measurement, run on the box with
//! `IOTADB_ACCEPT_BYTES=1073741824 IOTADB_ACCEPT_DIR=<disk dir> cargo test -p iotadb-server --test blob_acceptance -- --ignored --nocapture`.
//!
//! The payload is incompressible (splitmix64, seekable by offset so the expected bytes of any range are recomputed, not
//! stored) and is streamed to the socket in 1 MiB blocks, so the CLIENT holds one block too. Peak RSS is the kernel's
//! `VmHWM` of the server process, reset with `clear_refs` before each phase. Every line printed is `key=value`.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

fn free_port() -> u16 {
    common::free_port()
}

fn block(i: u64) -> [u8; 8] {
    let mut z = i.wrapping_add(1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (z ^ (z >> 31)).to_le_bytes()
}

/// Bytes `[start, start + buf.len())` of the payload of `seed`.
fn fill(seed: u64, start: u64, buf: &mut [u8]) {
    for (k, b) in buf.iter_mut().enumerate() {
        let o = start + k as u64;
        *b = block(o / 8 ^ seed.rotate_left(17))[(o % 8) as usize];
    }
}

fn payload_sha(seed: u64, total: u64) -> String {
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0;
    while at < total {
        let n = (total - at).min(buf.len() as u64) as usize;
        fill(seed, at, &mut buf[..n]);
        h.update(&buf[..n]);
        at += n as u64;
    }
    h.finalize().iter().map(|x| format!("{x:02x}")).collect()
}

fn status_kb(pid: u32, key: &str) -> u64 {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1)?.parse().ok())
        })
        .unwrap_or(0)
}

fn reset_peak(pid: u32) {
    let _ = std::fs::write(format!("/proc/{pid}/clear_refs"), "5");
}

struct Server {
    child: Child,
    port: u16,
    ports: (u16, u16, u16),
    dir: PathBuf,
}

impl Server {
    fn start(dir: &Path, ports: Option<(u16, u16, u16, u16)>) -> Server {
        let (http, resp, pg, blob) =
            ports.unwrap_or_else(|| (free_port(), free_port(), free_port(), free_port()));
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.args([http.to_string(), resp.to_string(), pg.to_string()])
            .env_clear()
            .env("IOTADB_DATA_DIR", dir)
            .env("IOTADB_BLOB_PORT", blob.to_string())
            .env(
                "IOTADB_ALLOW_UNAUTHENTICATED",
                "i-understand-every-face-is-open",
            )
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("spawn");
        let deadline = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(("127.0.0.1", blob)).is_err() {
            if let Some(st) = child.try_wait().unwrap() {
                panic!("server exited early: {st}");
            }
            assert!(Instant::now() < deadline, "no listener");
            std::thread::sleep(Duration::from_millis(50));
        }
        Server {
            child,
            port: blob,
            ports: (http, resp, pg),
            dir: dir.to_path_buf(),
        }
    }
    fn pid(&self) -> u32 {
        self.child.id()
    }
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
    fn restart(self) -> Server {
        let (dir, port, (h, r, p)) = (self.dir.clone(), self.port, self.ports);
        self.kill();
        Server::start(&dir, Some((h, r, p, port)))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Samples the server's VmRSS while a phase runs; `peak_kb` is the larger of the samples and the kernel's VmHWM.
struct Sampler {
    stop: Arc<AtomicBool>,
    max: Arc<AtomicU64>,
    handle: Option<std::thread::JoinHandle<()>>,
    pid: u32,
}

impl Sampler {
    fn start(pid: u32) -> Sampler {
        reset_peak(pid);
        let (stop, max) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        let (s2, m2) = (stop.clone(), max.clone());
        let handle = std::thread::spawn(move || {
            while !s2.load(Ordering::Relaxed) {
                m2.fetch_max(status_kb(pid, "VmRSS:"), Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        Sampler {
            stop,
            max,
            handle: Some(handle),
            pid,
        }
    }
    /// `(sampled max RSS MB, kernel VmHWM MB)`.
    fn finish(mut self) -> (u64, u64) {
        self.stop.store(true, Ordering::Relaxed);
        self.handle.take().unwrap().join().unwrap();
        (
            self.max.load(Ordering::Relaxed) / 1024,
            status_kb(self.pid, "VmHWM:") / 1024,
        )
    }
}

fn head_line(r: &mut BufReader<TcpStream>) -> (u16, std::collections::HashMap<String, String>) {
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    let status = line.split(' ').nth(1).unwrap().parse().unwrap();
    let mut h = std::collections::HashMap::new();
    loop {
        let mut l = String::new();
        r.read_line(&mut l).unwrap();
        let l = l.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            h.insert(k.to_ascii_lowercase(), v.trim().to_string());
        }
    }
    (status, h)
}

fn put_stream(
    port: u16,
    name: &str,
    seed: u64,
    total: u64,
    digest: &str,
    stop_after: Option<u64>,
) -> Option<u16> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(1800))).unwrap();
    s.write_all(format!("PUT /blob/{name} HTTP/1.1\r\nhost: x\r\nx-content-sha256: {digest}\r\ncontent-length: {total}\r\nconnection: close\r\n\r\n").as_bytes()).unwrap();
    let mut buf = vec![0u8; 1 << 20];
    let mut at = 0;
    while at < total {
        if stop_after.is_some_and(|n| at >= n) {
            return None; // caller kills the server with the connection still open
        }
        let n = (total - at).min(buf.len() as u64) as usize;
        fill(seed, at, &mut buf[..n]);
        s.write_all(&buf[..n]).unwrap();
        at += n as u64;
    }
    let mut r = BufReader::new(s);
    Some(head_line(&mut r).0)
}

/// GET into a hasher without keeping the body. Returns `(status, sha256 of what arrived, bytes)`.
fn get_hash(port: u16, name: &str, range: Option<&str>) -> (u16, String, u64) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(1800))).unwrap();
    let rng = range.map(|r| format!("range: {r}\r\n")).unwrap_or_default();
    s.write_all(
        format!("GET /blob/{name} HTTP/1.1\r\nhost: x\r\n{rng}connection: close\r\n\r\n")
            .as_bytes(),
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let (status, h) = head_line(&mut r);
    let want: u64 = h
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let (mut hash, mut got, mut buf) = (Sha256::new(), 0u64, vec![0u8; 1 << 20]);
    while got < want {
        let n = r.read(&mut buf).unwrap();
        assert!(n > 0, "the body ended early at {got} of {want}");
        hash.update(&buf[..n]);
        got += n as u64;
    }
    (
        status,
        hash.finalize().iter().map(|x| format!("{x:02x}")).collect(),
        got,
    )
}

fn head_status(port: u16, name: &str) -> (u16, u64) {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(
        format!("HEAD /blob/{name} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n").as_bytes(),
    )
    .unwrap();
    let mut r = BufReader::new(s);
    let (st, h) = head_line(&mut r);
    (
        st,
        h.get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0),
    )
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

fn mb(b: u64) -> f64 {
    b as f64 / 1048576.0
}

#[test]
#[ignore = "a measurement: run on the box with IOTADB_ACCEPT_BYTES and IOTADB_ACCEPT_DIR"]
fn blob_acceptance_measurement() {
    let total: u64 = std::env::var("IOTADB_ACCEPT_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1 << 30)
        / 8
        * 8;
    let root = PathBuf::from(
        std::env::var("IOTADB_ACCEPT_DIR")
            .expect("IOTADB_ACCEPT_DIR: a directory on disk (not tmpfs)"),
    );
    let dir = root.join(format!("accept-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let chunks = || count_files(&dir.join("blob").join("chunks"));
    println!(
        "payload_bytes={total} chunking=default(256KiB/1MiB/4MiB) data_dir_on_disk={}",
        dir.display()
    );
    let t = Instant::now();
    let digest = payload_sha(1, total);
    println!("client_sha256_pass_secs={:.1}", t.elapsed().as_secs_f64());
    let srv = Server::start(&dir, None);
    let (pid, port) = (srv.pid(), srv.port);
    println!("server_rss_idle_mb={}", status_kb(pid, "VmRSS:") / 1024);
    let name = format!("oci/blobs/sha256-{digest}");

    // 1. push
    let sam = Sampler::start(pid);
    let t = Instant::now();
    let st = put_stream(port, &name, 1, total, &digest, None).unwrap();
    let push = t.elapsed().as_secs_f64();
    let (rss, hwm) = sam.finish();
    println!("push_status={st} push_secs={push:.1} push_MBps={:.1} push_peak_rss_mb_sampled={rss} push_peak_rss_mb_VmHWM={hwm} chunk_files={}", mb(total) / push, chunks());
    assert_eq!(st, 201);

    // 2. existence by digest
    let (st, len) = head_status(port, &name);
    println!("head_by_digest_status={st} head_size={len}");
    assert_eq!((st, len), (200, total));

    // 3. pull by digest, equal bytes
    let sam = Sampler::start(pid);
    let t = Instant::now();
    let (st, got, n) = get_hash(port, &name, None);
    let pull = t.elapsed().as_secs_f64();
    let (rss, hwm) = sam.finish();
    println!("pull_status={st} pull_secs={pull:.1} pull_MBps={:.1} pull_bytes={n} pull_sha256_equal={} pull_peak_rss_mb_sampled={rss} pull_peak_rss_mb_VmHWM={hwm}", mb(total) / pull, got == digest);
    assert_eq!((st, got.as_str()), (200, digest.as_str()));

    // 4. ranged read of the middle: 206, equal bytes, and the server did not materialise the object
    let (mid, len) = (total / 2 / 8 * 8, 1u64 << 20);
    let sam = Sampler::start(pid);
    let t = Instant::now();
    let (st, got, n) = get_hash(port, &name, Some(&format!("bytes={mid}-{}", mid + len - 1)));
    let rt = t.elapsed().as_secs_f64();
    let (rss, hwm) = sam.finish();
    let mut want = vec![0u8; len as usize];
    fill(1, mid, &mut want);
    let want_sha: String = Sha256::digest(&want)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect();
    println!("range_status={st} range_bytes={n} range_equal={} range_secs={rt:.3} range_peak_rss_mb_sampled={rss} range_peak_rss_mb_VmHWM={hwm}", got == want_sha);
    assert_eq!((st, n, got), (206, len, want_sha));

    // 5. mount is O(1): no new chunk files
    let (before, t) = (chunks(), Instant::now());
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.write_all(format!("POST /blob/mounted/layer/mount?from={name} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n").as_bytes()).unwrap();
    let (st, _) = head_line(&mut BufReader::new(s));
    println!(
        "mount_status={st} mount_secs={:.4} chunk_files_before={before} chunk_files_after={}",
        t.elapsed().as_secs_f64(),
        chunks()
    );
    assert_eq!((st, chunks()), (201, before));

    // 6. digest mismatch leaves nothing visible
    let bad = (total / 4).min(64 << 20) / 8 * 8;
    let st = put_stream(port, "bad/mismatch", 2, bad, &digest, None).unwrap();
    println!(
        "mismatch_status={st} mismatch_visible_status={}",
        head_status(port, "bad/mismatch").0
    );
    assert_eq!((st, head_status(port, "bad/mismatch").0), (422, 404));

    // 7. kill -9 after the commit: still readable, byte-equal
    let srv = srv.restart();
    let (st, len) = head_status(srv.port, &name);
    let t = Instant::now();
    let (gst, got, _) = get_hash(srv.port, &name, None);
    println!("after_kill_commit_head={st}/{len} after_kill_commit_pull_status={gst} after_kill_commit_sha256_equal={} secs={:.1}", got == digest, t.elapsed().as_secs_f64());
    assert_eq!(
        (st, len, gst, got.as_str()),
        (200, total, 200, digest.as_str())
    );

    // 8. kill -9 mid-upload: no visible blob, no ref
    let half = (total / 2).min(256 << 20) / 8 * 8;
    let half_digest = payload_sha(3, half * 2);
    let _ = put_stream(
        srv.port,
        "half/upload",
        3,
        half * 2,
        &half_digest,
        Some(half),
    );
    println!("mid_upload_chunk_files={}", chunks());
    let srv = srv.restart();
    let (st, _) = head_status(srv.port, "half/upload");
    let refs = std::fs::read_to_string(dir.join("blob").join("refs.log"))
        .map(|s| s.contains("half/upload"))
        .unwrap_or(false)
        || std::fs::read(dir.join("blob").join("refs.log"))
            .map(|b| String::from_utf8_lossy(&b).contains("half/upload"))
            .unwrap_or(false);
    println!("after_kill_mid_upload_head_status={st} ref_record_for_it={refs} (its chunks stay as unreferenced files until GC)");
    assert_eq!((st, refs), (404, false));
    srv.kill();
    let disk_mb = std::process::Command::new("du")
        .args(["-sm"])
        .arg(&dir)
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    println!(
        "data_dir_du_mb={}",
        disk_mb.split_whitespace().next().unwrap_or("?")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

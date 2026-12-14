//! The blob face through the REAL server process (`IOTADB_BLOB_PORT`): streaming PUT with the client's expected SHA-256,
//! GET with Range, HEAD, DELETE (name only), mount, authentication, hostile names, and what survives SIGKILL.
//!
//! Green rows run on the real code. The `mutant_*` tests (built with `--features mutants`, debug) switch one named defect on
//! in the server via `IOTADB_MUTANT` and assert that the violation IS observed, so a mutant that does not apply fails.
//! SIGKILL cannot expose a missing fsync (the page cache survives a process kill); the fsync defects are covered by the
//! engine's write-order trace (`src/blob/tests.rs`). Here SIGKILL covers ORDERING: the ref moves only after the digest
//! verified and every chunk is durable.

mod common;

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kleis::{CreateKeyMeta, CredentialStore};
use sha2::{Digest, Sha256};

const CHUNKS: &str = "1024,4096,16384";

fn free_port() -> u16 {
    common::free_port()
}

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".test-data")
        .join(format!("blob-face-{tag}-{}", std::process::id()));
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

#[derive(Clone, Copy)]
struct Ports {
    http: u16,
    resp: u16,
    pg: u16,
    blob: u16,
}

impl Ports {
    fn new() -> Ports {
        Ports {
            http: free_port(),
            resp: free_port(),
            pg: free_port(),
            blob: free_port(),
        }
    }
}

struct Server {
    child: Child,
    ports: Ports,
}

impl Server {
    /// `env` is everything the server sees besides the data directory, ports and chunk parameters.
    fn start(ports: Ports, data_dir: &Path, env: &[(&str, &str)]) -> Server {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.args([
            ports.http.to_string(),
            ports.resp.to_string(),
            ports.pg.to_string(),
        ])
        .env_clear()
        .env("IOTADB_DATA_DIR", data_dir)
        .env("IOTADB_BLOB_PORT", ports.blob.to_string())
        .env("IOTADB_BLOB_CHUNK", CHUNKS)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn iotadb-server");
        let deadline = Instant::now() + Duration::from_secs(30);
        while TcpStream::connect(("127.0.0.1", ports.blob)).is_err() {
            if let Some(st) = child.try_wait().unwrap() {
                panic!("iotadb-server exited early: {st}");
            }
            assert!(Instant::now() < deadline, "the blob face did not listen");
            std::thread::sleep(Duration::from_millis(50));
        }
        Server { child, ports }
    }

    fn open(ports: Ports, data_dir: &Path) -> Server {
        Server::start(
            ports,
            data_dir,
            &[(
                "IOTADB_ALLOW_UNAUTHENTICATED",
                "i-understand-every-face-is-open",
            )],
        )
    }

    /// SIGKILL: no shutdown path, exactly a crash.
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

struct Resp {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Resp {
    fn h(&self, k: &str) -> &str {
        self.headers.get(k).map_or("", String::as_str)
    }
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).to_string()
    }
}

fn read_response(r: &mut BufReader<TcpStream>, head_only: bool) -> std::io::Result<Resp> {
    let mut line = String::new();
    r.read_line(&mut line)?;
    let status: u16 = line
        .split(' ')
        .nth(1)
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| std::io::Error::other(format!("no status line: {line:?}")))?;
    let mut headers = HashMap::new();
    loop {
        let mut l = String::new();
        r.read_line(&mut l)?;
        let l = l.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.insert(k.to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let mut body = Vec::new();
    if !head_only && status != 204 {
        if let Some(n) = headers
            .get("content-length")
            .and_then(|v| v.parse::<usize>().ok())
        {
            body.resize(n, 0);
            r.read_exact(&mut body)?;
        }
    }
    Ok(Resp {
        status,
        headers,
        body,
    })
}

/// One request on its own connection. `target` is sent verbatim (no encoding).
fn try_request(
    port: u16,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> std::io::Result<Resp> {
    let mut s = TcpStream::connect(("127.0.0.1", port))?;
    s.set_read_timeout(Some(Duration::from_secs(60)))?;
    let mut head = format!("{method} {target} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if method == "PUT" || !body.is_empty() {
        head.push_str(&format!("content-length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes())?;
    s.write_all(body)?;
    read_response(&mut BufReader::new(s), method == "HEAD")
}

fn request(port: u16, method: &str, target: &str, headers: &[(&str, &str)], body: &[u8]) -> Resp {
    try_request(port, method, target, headers, body)
        .unwrap_or_else(|e| panic!("{method} {target}: {e}"))
}

fn put(port: u16, name: &str, body: &[u8], digest: &str) -> Resp {
    request(
        port,
        "PUT",
        &format!("/blob/{name}"),
        &[("x-content-sha256", digest)],
        body,
    )
}

fn get(port: u16, name: &str, range: Option<&str>) -> Resp {
    match range {
        Some(r) => request(port, "GET", &format!("/blob/{name}"), &[("range", r)], b""),
        None => request(port, "GET", &format!("/blob/{name}"), &[], b""),
    }
}

fn head(port: u16, name: &str) -> Resp {
    request(port, "HEAD", &format!("/blob/{name}"), &[], b"")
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

fn chunk_files(data: &Path) -> usize {
    count_files(&data.join("blob").join("chunks"))
}

#[test]
fn put_get_range_head_mount_delete_through_the_server() {
    let dir = scratch("roundtrip");
    let srv = Server::open(Ports::new(), &dir);
    let p = srv.ports.blob;
    let body = data(1, 3 * 1024 * 1024 + 17);
    let d = sha(&body);
    let r = put(p, "oci/blobs/sha256-abc", &body, &d);
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(r.text().contains(&d));
    let h = head(p, "oci/blobs/sha256-abc");
    assert_eq!(
        (
            h.status,
            h.h("content-length"),
            h.h("x-content-sha256"),
            h.h("accept-ranges")
        ),
        (200, body.len().to_string().as_str(), d.as_str(), "bytes")
    );
    assert!(h.body.is_empty());
    let g = get(p, "oci/blobs/sha256-abc", None);
    assert_eq!((g.status, sha(&g.body)), (200, d.clone()));
    let mid = body.len() / 2;
    let r = get(
        p,
        "oci/blobs/sha256-abc",
        Some(&format!("bytes={mid}-{}", mid + 999)),
    );
    assert_eq!(
        (r.status, r.h("content-range")),
        (
            206,
            format!("bytes {mid}-{}/{}", mid + 999, body.len()).as_str()
        )
    );
    assert_eq!(r.body, body[mid..mid + 1000]);
    let r = get(p, "oci/blobs/sha256-abc", Some("bytes=-10"));
    assert_eq!((r.status, r.body), (206, body[body.len() - 10..].to_vec()));
    let r = get(
        p,
        "oci/blobs/sha256-abc",
        Some(&format!("bytes={}-", body.len() - 3)),
    );
    assert_eq!((r.status, r.body), (206, body[body.len() - 3..].to_vec()));
    let r = get(
        p,
        "oci/blobs/sha256-abc",
        Some(&format!("bytes={}-", body.len())),
    );
    assert_eq!(
        (r.status, r.h("content-range")),
        (416, format!("bytes */{}", body.len()).as_str())
    );
    let r = get(p, "oci/blobs/sha256-abc", Some("bytes=0-1,5-6"));
    assert_eq!(
        (r.status, r.body.len()),
        (200, body.len()),
        "multi-range is served whole"
    );
    // mount: a ref add, no new chunk files
    let before = chunk_files(&dir);
    let r = request(
        p,
        "POST",
        "/blob/other/name/mount?from=oci/blobs/sha256-abc",
        &[],
        b"",
    );
    assert_eq!(r.status, 201, "{}", r.text());
    assert!(r.text().contains("\"copied_bytes\":0"));
    assert_eq!(chunk_files(&dir), before, "mount copied no chunk");
    assert_eq!(sha(&get(p, "other/name", None).body), d);
    assert_eq!(
        request(p, "POST", "/blob/x/mount?from=missing", &[], b"").status,
        404
    );
    // delete drops the name only
    assert_eq!(
        request(p, "DELETE", "/blob/oci/blobs/sha256-abc", &[], b"").status,
        204
    );
    assert_eq!(
        (
            head(p, "oci/blobs/sha256-abc").status,
            request(p, "DELETE", "/blob/oci/blobs/sha256-abc", &[], b"").status
        ),
        (404, 404)
    );
    assert_eq!(
        chunk_files(&dir),
        before,
        "DELETE removed the name, not the bytes (no GC yet)"
    );
    assert_eq!(
        sha(&get(p, "other/name", None).body),
        d,
        "the mounted name survives the delete of its source"
    );
    // other methods and shapes
    assert_eq!(request(p, "PATCH", "/blob/a", &[], b"").status, 405);
    assert_eq!(
        request(p, "PUT", "/blob/a", &[("x-content-sha256", &d)], b"").status,
        422,
        "an empty body is not that digest"
    );
    srv.kill();
}

#[test]
fn a_wrong_digest_is_refused_by_name_and_nothing_becomes_visible() {
    let dir = scratch("mismatch");
    let ports = Ports::new();
    let srv = Server::open(ports, &dir);
    let body = data(2, 500_000);
    let r = put(ports.blob, "bad", &body, &sha(b"not this"));
    assert_eq!(r.status, 422, "{}", r.text());
    assert!(r.text().contains("\"error\":\"digest_mismatch\"") && r.text().contains(&sha(&body)));
    assert_eq!(head(ports.blob, "bad").status, 404);
    assert_eq!(
        request(ports.blob, "PUT", "/blob/bad", &[], &body).status,
        428,
        "the digest header is required"
    );
    assert_eq!(
        request(
            ports.blob,
            "PUT",
            "/blob/bad",
            &[("x-content-sha256", "XYZ")],
            &body
        )
        .status,
        400
    );
    srv.kill();
    let srv = Server::open(ports, &dir);
    assert_eq!(
        head(ports.blob, "bad").status,
        404,
        "still nothing after a restart"
    );
    assert_eq!(
        std::fs::metadata(dir.join("blob").join("refs.log"))
            .unwrap()
            .len(),
        0,
        "no ref record was ever written"
    );
    drop(srv);
}

/// Start a PUT of `total` bytes, send `sent` of them, and wait until some chunks are durable. The connection stays open.
fn half_upload(ports: Ports, dir: &Path, name: &str, body: &[u8], sent: usize) -> TcpStream {
    // Wait for chunks of THIS upload, not for the directory to hold four: an earlier committed blob already makes that true, and
    // the caller then asserts on files the server had not written yet (a timing flake under load).
    let base = chunk_files(dir);
    let mut s = TcpStream::connect(("127.0.0.1", ports.blob)).unwrap();
    let head = format!("PUT /blob/{name} HTTP/1.1\r\nhost: x\r\nx-content-sha256: {}\r\ncontent-length: {}\r\n\r\n", sha(body), body.len());
    s.write_all(head.as_bytes()).unwrap();
    s.write_all(&body[..sent]).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while chunk_files(dir) < base + 4 {
        assert!(
            Instant::now() < deadline,
            "no chunk of the upload became durable"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    s
}

#[test]
fn kill_mid_upload_leaves_no_blob_and_kill_after_commit_leaves_it_readable() {
    let dir = scratch("kill");
    let ports = Ports::new();
    let kept = data(3, 2 * 1024 * 1024);
    let srv = Server::open(ports, &dir);
    assert_eq!(put(ports.blob, "kept", &kept, &sha(&kept)).status, 201);
    let big = data(4, 6 * 1024 * 1024);
    let before = chunk_files(&dir);
    let conn = half_upload(ports, &dir, "half", &big, 3 * 1024 * 1024);
    assert!(
        chunk_files(&dir) > before,
        "chunks of the unfinished upload are on disk"
    );
    assert_eq!(
        head(ports.blob, "half").status,
        404,
        "not visible while uploading"
    );
    srv.kill(); // SIGKILL mid-upload
    drop(conn);
    let srv = Server::open(ports, &dir);
    assert_eq!(
        head(ports.blob, "half").status,
        404,
        "a blob killed mid-upload is NOT visible after the restart"
    );
    let g = get(ports.blob, "kept", None);
    assert_eq!(
        (g.status, g.body),
        (200, kept.clone()),
        "the blob committed before the kill is readable after it"
    );
    let refs = std::fs::read(dir.join("blob").join("refs.log")).unwrap();
    assert!(
        !String::from_utf8_lossy(&refs).contains("half"),
        "no ref record for the unfinished upload"
    );
    srv.kill();
    // Control: the same check on a wiped directory fails to find the committed blob, so "kept" above is not vacuous.
    let wiped = scratch("kill-wiped");
    let srv = Server::open(ports, &wiped);
    assert_eq!(head(ports.blob, "kept").status, 404);
    drop(srv);
}

#[test]
fn hostile_names_are_refused_in_every_class_with_zero_side_effects() {
    let dir = scratch("names");
    let srv = Server::open(Ports::new(), &dir);
    let p = srv.ports.blob;
    let ok_digest = sha(b"0123456789");
    let long = "a".repeat(201);
    let rows: Vec<(String, &str)> = vec![
        (long, "201 bytes"),
        ("..".into(), "dotdot"),
        ("a/../b".into(), "dotdot segment"),
        ("../../etc/passwd".into(), "traversal"),
        ("%2e%2e/%2e%2e/x".into(), "percent-encoded traversal"),
        ("a%2fb".into(), "percent-encoded slash"),
        ("a%00b".into(), "percent-encoded NUL"),
        ("a%0d%0ab".into(), "percent-encoded CRLF"),
        ("/abs".into(), "leading slash"),
        ("a/".into(), "trailing slash"),
        ("a//b".into(), "empty segment"),
        ("./a".into(), "dot segment"),
        ("a\x01b".into(), "raw control"),
        ("a\tb".into(), "raw tab"),
        ("a\\b".into(), "backslash"),
        ("caf\u{e9}".into(), "non-ascii"),
        ("x/mount".into(), "mount route segment"),
    ];
    for (name, class) in &rows {
        let target = format!("/blob/{name}");
        for method in ["PUT", "GET", "HEAD", "DELETE"] {
            let hdr: &[(&str, &str)] = if method == "PUT" {
                &[("x-content-sha256", ok_digest.as_str())]
            } else {
                &[]
            };
            let body: &[u8] = if method == "PUT" { b"0123456789" } else { b"" };
            let r = try_request(p, method, &target, hdr, body);
            match r {
                Ok(r) => assert_eq!(
                    r.status,
                    400,
                    "{class}: {method} {name:?} answered {} {}",
                    r.status,
                    r.text()
                ),
                Err(e) => panic!("{class}: {method} {name:?}: {e}"),
            }
        }
        let r = request(p, "POST", &format!("/blob/ok/mount?from={name}"), &[], b"");
        assert_eq!(r.status, 400, "{class}: mount from {name:?}");
        let r = request(p, "POST", &format!("/blob/{name}/mount?from=ok"), &[], b"");
        assert!(
            r.status == 400 || r.status == 404,
            "{class}: mount to {name:?} answered {}",
            r.status
        );
    }
    assert_eq!(request(p, "GET", "/elsewhere", &[], b"").status, 404);
    assert_eq!(request(p, "GET", "/blob", &[], b"").status, 404);
    assert_eq!(
        count_files(&dir.join("blob").join("chunks"))
            + count_files(&dir.join("blob").join("manifests")),
        0,
        "no chunk or manifest"
    );
    assert_eq!(
        std::fs::metadata(dir.join("blob").join("refs.log"))
            .unwrap()
            .len(),
        0,
        "no ref record"
    );
    assert!(!dir.parent().unwrap().join("etc").exists());
    let top: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert!(
        top.iter().all(|n| !n.contains("..") && !n.contains('%')),
        "nothing unexpected under the data dir: {top:?}"
    );
    srv.kill();
}

#[test]
fn every_route_needs_a_kleis_key_with_the_access_scope() {
    let root = scratch("auth");
    let mut store = CredentialStore::open(&root.join("kleis")).unwrap();
    let good = store
        .create_with_meta(
            "acme",
            "svc",
            "test",
            None,
            1,
            CreateKeyMeta {
                owner_sub: "svc".into(),
                scopes: vec!["iotadb:access".into()],
                ..CreateKeyMeta::default()
            },
        )
        .unwrap()
        .key;
    let noscope = store
        .create_with_meta(
            "acme",
            "svc2",
            "test",
            None,
            1,
            CreateKeyMeta {
                owner_sub: "svc".into(),
                scopes: vec![],
                ..CreateKeyMeta::default()
            },
        )
        .unwrap()
        .key;
    let other_tenant = store
        .create_with_meta(
            "globex",
            "svc3",
            "test",
            None,
            1,
            CreateKeyMeta {
                owner_sub: "svc".into(),
                scopes: vec!["iotadb:access".into()],
                ..CreateKeyMeta::default()
            },
        )
        .unwrap()
        .key;
    drop(store);
    let ports = Ports::new();
    let kdir = root.join("kleis");
    let srv = Server::start(
        ports,
        &root.join("data"),
        &[
            ("IOTADB_KLEIS_DIR", kdir.to_str().unwrap()),
            ("IOTADB_AUTH_TENANT", "acme"),
        ],
    );
    let body = data(5, 10_000);
    let d = sha(&body);
    let bearer = |k: &str| format!("Bearer {k}");
    let p = ports.blob;
    // refusals, per route, per class of credential: the body is never stored
    let routes: [(&str, &str); 5] = [
        ("PUT", "/blob/a"),
        ("GET", "/blob/a"),
        ("HEAD", "/blob/a"),
        ("DELETE", "/blob/a"),
        ("POST", "/blob/b/mount?from=a"),
    ];
    for (method, target) in routes {
        for (label, auth, want) in [
            ("no key", None, 401u16),
            ("garbage key", Some("Bearer nope"), 401),
            ("wrong scheme", Some("Basic abc"), 401),
            ("no scope", Some(bearer(&noscope).leak() as &str), 403),
            (
                "other tenant",
                Some(bearer(&other_tenant).leak() as &str),
                401,
            ),
        ] {
            let mut h: Vec<(&str, &str)> = vec![("x-content-sha256", d.as_str())];
            if let Some(a) = auth {
                h.push(("authorization", a));
            }
            let b: &[u8] = if method == "PUT" { &body } else { b"" };
            let r = try_request(p, method, target, &h, b);
            // A refusal may close before the body is read; a reset after the 401 is the same refusal.
            if let Ok(r) = r {
                assert_eq!(r.status, want, "{method} {target} with {label}");
            }
        }
    }
    let r = try_request(p, "GET", "/not-a-blob-route", &[], b"").unwrap();
    assert_eq!(
        r.status, 401,
        "an unmatched path is refused before it is found missing"
    );
    assert_eq!(
        count_files(&root.join("data").join("blob").join("chunks")),
        0,
        "no refused PUT stored a byte"
    );
    // control: the same requests with the good key work
    let a = bearer(&good);
    let r = request(
        p,
        "PUT",
        "/blob/a",
        &[("x-content-sha256", &d), ("authorization", &a)],
        &body,
    );
    assert_eq!(r.status, 201, "{}", r.text());
    let r = request(p, "GET", "/blob/a", &[("authorization", &a)], b"");
    assert_eq!((r.status, r.body), (200, body.clone()));
    assert_eq!(
        request(
            p,
            "POST",
            "/blob/b/mount?from=a",
            &[("authorization", &a)],
            b""
        )
        .status,
        201
    );
    srv.kill();
}

#[test]
fn a_chunked_put_and_an_oversized_put_are_refused_before_any_body_is_read() {
    let dir = scratch("limits");
    let ports = Ports::new();
    let srv = Server::start(
        ports,
        &dir,
        &[
            (
                "IOTADB_ALLOW_UNAUTHENTICATED",
                "i-understand-every-face-is-open",
            ),
            ("IOTADB_BLOB_MAX_BYTES", "1000"),
        ],
    );
    let d = sha(b"x");
    let mut s = TcpStream::connect(("127.0.0.1", ports.blob)).unwrap();
    s.write_all(format!("PUT /blob/a HTTP/1.1\r\nhost: x\r\nx-content-sha256: {d}\r\ntransfer-encoding: chunked\r\n\r\n1\r\nx\r\n0\r\n\r\n").as_bytes()).unwrap();
    assert_eq!(
        read_response(&mut BufReader::new(s), false).unwrap().status,
        411
    );
    let mut s = TcpStream::connect(("127.0.0.1", ports.blob)).unwrap();
    s.write_all(format!("PUT /blob/a HTTP/1.1\r\nhost: x\r\nx-content-sha256: {d}\r\ncontent-length: 1001\r\n\r\n").as_bytes()).unwrap();
    assert_eq!(
        read_response(&mut BufReader::new(s), false).unwrap().status,
        413,
        "refused on the header alone"
    );
    let r = put(ports.blob, "a", &vec![7u8; 1000], &sha(&vec![7u8; 1000]));
    assert_eq!(r.status, 201, "the limit is inclusive");
    // Expect: 100-continue is honoured (curl sends it for large bodies)
    let mut s = TcpStream::connect(("127.0.0.1", ports.blob)).unwrap();
    s.write_all(format!("PUT /blob/e HTTP/1.1\r\nhost: x\r\nexpect: 100-continue\r\nx-content-sha256: {}\r\ncontent-length: 5\r\nconnection: close\r\n\r\n", sha(b"hello")).as_bytes()).unwrap();
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
    assert!(line.starts_with("HTTP/1.1 100"), "{line}");
    r.read_line(&mut line).unwrap();
    s.write_all(b"hello").unwrap();
    assert_eq!(read_response(&mut r, false).unwrap().status, 201);
    srv.kill();
}

#[test]
fn a_flipped_byte_in_a_stored_chunk_is_never_served() {
    let dir = scratch("corrupt");
    let ports = Ports::new();
    let srv = Server::open(ports, &dir);
    let body = data(6, 400_000);
    assert_eq!(put(ports.blob, "c", &body, &sha(&body)).status, 201);
    // flip one byte of one chunk file
    let bucket = std::fs::read_dir(dir.join("blob").join("chunks"))
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    let file = std::fs::read_dir(&bucket)
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    let mut bytes = std::fs::read(&file).unwrap();
    bytes[0] ^= 0xff;
    std::fs::write(&file, bytes).unwrap();
    match try_request(ports.blob, "GET", "/blob/c", &[], b"") {
        Ok(r) => assert!(
            r.body != body && r.body.len() < body.len(),
            "wrong bytes must never be delivered as a whole object"
        ),
        Err(_) => {} // the connection was cut mid-stream: that is the contract
    }
    srv.kill();
}

// ── mutants: each switches one defect on in the server and asserts the violation is OBSERVED ───────────────────────────

#[cfg(feature = "mutants")]
#[test]
fn mutant_skip_digest_check_makes_a_wrong_digest_visible() {
    let dir = scratch("mut-digest");
    let ports = Ports::new();
    let srv = Server::start(
        ports,
        &dir,
        &[
            (
                "IOTADB_ALLOW_UNAUTHENTICATED",
                "i-understand-every-face-is-open",
            ),
            ("IOTADB_MUTANT", "blob-skip-digest-check"),
        ],
    );
    let body = data(7, 100_000);
    let r = put(ports.blob, "bad", &body, &sha(b"not this"));
    assert_eq!(
        r.status,
        201,
        "the mutant did not apply (the real code answers 422): {}",
        r.text()
    );
    assert_eq!(
        head(ports.blob, "bad").status,
        200,
        "the violation: a wrong-digest blob is visible"
    );
    srv.kill();
}

#[cfg(feature = "mutants")]
#[test]
fn mutant_ref_early_makes_a_half_upload_visible_after_a_kill() {
    let dir = scratch("mut-early");
    let ports = Ports::new();
    let env = [
        (
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        ),
        ("IOTADB_MUTANT", "blob-ref-early"),
    ];
    let srv = Server::start(ports, &dir, &env);
    let big = data(8, 6 * 1024 * 1024);
    let conn = half_upload(ports, &dir, "half", &big, 3 * 1024 * 1024);
    // The mutant moves the ref once the first piece of the body is stored: wait for that record, then kill mid-upload.
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::fs::metadata(dir.join("blob").join("refs.log")).map_or(0, |m| m.len()) == 0 {
        assert!(Instant::now() < deadline, "the mutant did not apply: no early ref record was written (the real code writes none until the digest verified)");
        std::thread::sleep(Duration::from_millis(20));
    }
    srv.kill();
    drop(conn);
    let srv = Server::start(
        ports,
        &dir,
        &[(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        )],
    );
    let refs = String::from_utf8_lossy(&std::fs::read(dir.join("blob").join("refs.log")).unwrap())
        .replace('\0', ".")
        .chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect::<String>();
    assert_eq!(head(ports.blob, "half").status, 200, "the mutant did not apply: the real code leaves nothing visible (refs.log: {refs:?}, chunk files: {})", chunk_files(&dir));
    drop(srv);
}

#[cfg(feature = "mutants")]
#[test]
fn mutant_no_name_validation_lets_a_hostile_name_in() {
    let dir = scratch("mut-names");
    let ports = Ports::new();
    let srv = Server::start(
        ports,
        &dir,
        &[
            (
                "IOTADB_ALLOW_UNAUTHENTICATED",
                "i-understand-every-face-is-open",
            ),
            ("IOTADB_MUTANT", "blob-no-name-validation"),
        ],
    );
    let body = data(9, 1000);
    let r = put(ports.blob, "a/../b", &body, &sha(&body));
    assert_eq!(
        r.status,
        201,
        "the mutant did not apply (the real code answers 400): {}",
        r.text()
    );
    srv.kill();
}

#[test]
fn range_and_mount_edge_cases() {
    let dir = scratch("edges");
    let srv = Server::open(Ports::new(), &dir);
    let p = srv.ports.blob;
    let body = data(21, 1000);
    assert_eq!(put(p, "b", &body, &sha(&body)).status, 201);
    let rng = |r: &str| get(p, "b", Some(r));
    let whole = |r: &str| {
        let x = rng(r);
        assert_eq!(
            (x.status, x.body.len()),
            (200, 1000),
            "{r}: an unusable range header is ignored, the whole object is served"
        );
    };
    for r in [
        "bytes=5-2",
        "bytes=abc",
        "items=0-5",
        "bytes=0-99999999999999999999",
        "bytes=",
        "bytes=-",
        "bytes=1-2-3",
        "bytes= 1 - 2 x",
    ] {
        whole(r);
    }
    let part = |r: &str, a: usize, b: usize| {
        let x = rng(r);
        assert_eq!(
            (x.status, x.h("content-range").to_string(), x.body.clone()),
            (206, format!("bytes {a}-{b}/1000"), body[a..=b].to_vec()),
            "{r}"
        );
    };
    part("bytes=900-5000", 900, 999);
    part("bytes=-5000", 0, 999);
    part("bytes=999-999", 999, 999);
    part("bytes=0-0", 0, 0);
    part("bytes=-1", 999, 999);
    for r in [
        "bytes=1000-",
        "bytes=-0",
        "bytes=1000-1000",
        "bytes=5000-6000",
    ] {
        let x = rng(r);
        assert_eq!(
            (x.status, x.h("content-range")),
            (416, "bytes */1000"),
            "{r}"
        );
    }
    // an empty blob: readable, and every range is unsatisfiable
    assert_eq!(put(p, "empty", b"", &sha(b"")).status, 201);
    let e = get(p, "empty", None);
    assert_eq!(
        (e.status, e.body.len(), e.h("content-length")),
        (200, 0, "0")
    );
    assert_eq!(get(p, "empty", Some("bytes=0-0")).status, 416);
    assert_eq!(head(p, "empty").h("content-length"), "0");
    // mount edge cases
    assert_eq!(
        request(p, "POST", "/blob/b/mount?from=b", &[], b"").status,
        201,
        "mounting a name onto itself is a no-op ref add"
    );
    assert_eq!(get(p, "b", None).body, body);
    assert_eq!(
        put(p, "other", b"other bytes", &sha(b"other bytes")).status,
        201
    );
    assert_eq!(
        request(p, "POST", "/blob/other/mount?from=b", &[], b"").status,
        201,
        "mount onto an existing name replaces it"
    );
    assert_eq!(get(p, "other", None).body, body);
    for t in [
        "/blob/m/mount",
        "/blob/m/mount?from=",
        "/blob/m/mount?from=b&x=1",
        "/blob/m/mount?x=b",
        "/blob/m/mount?from=b&from=b",
        "/blob/m/mount?from=../b",
        "/blob/../m/mount?from=b",
        "/blob/m/mount?from=%62",
    ] {
        let r = request(p, "POST", t, &[], b"");
        assert_eq!(r.status, 400, "{t}: {}", r.text());
    }
    assert_eq!(
        request(p, "POST", "/blob/m/mount?from=nothere", &[], b"").status,
        404
    );
    assert_eq!(
        request(p, "POST", "/blob/m/mount?from=b", &[], b"x").status,
        400,
        "a body on a mount is refused"
    );
    assert_eq!(
        head(p, "m").status,
        404,
        "no failed mount left a name behind"
    );
    // PUT over an existing name replaces it atomically
    let new = data(22, 300);
    assert_eq!(put(p, "b", &new, &sha(&new)).status, 201);
    assert_eq!(get(p, "b", None).body, new);
    // a Content-Length that is not plain digits is refused
    for cl in ["+5", "0x5", "5 5", "-1", "5,5", "٥"] {
        let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
        s.write_all(format!("PUT /blob/cl HTTP/1.1\r\nhost: x\r\nx-content-sha256: {}\r\ncontent-length: {cl}\r\nconnection: close\r\n\r\nhello", sha(b"hello")).as_bytes()).unwrap();
        let r = read_response(&mut BufReader::new(s), false).unwrap();
        assert_eq!(r.status, 400, "content-length {cl:?}");
    }
    assert_eq!(head(p, "cl").status, 404);
    // two different Content-Length values is a smuggling shape
    let mut s = TcpStream::connect(("127.0.0.1", p)).unwrap();
    s.write_all(format!("PUT /blob/cl HTTP/1.1\r\nhost: x\r\nx-content-sha256: {}\r\ncontent-length: 5\r\ncontent-length: 6\r\nconnection: close\r\n\r\nhello", sha(b"hello")).as_bytes()).unwrap();
    assert_eq!(
        read_response(&mut BufReader::new(s), false).unwrap().status,
        400
    );
    srv.kill();
}

#[test]
fn connections_over_the_cap_are_answered_503_and_the_cap_frees_up() {
    let dir = scratch("conncap");
    let ports = Ports::new();
    let srv = Server::start(
        ports,
        &dir,
        &[
            (
                "IOTADB_ALLOW_UNAUTHENTICATED",
                "i-understand-every-face-is-open",
            ),
            ("IOTADB_BLOB_MAX_CONNS", "2"),
        ],
    );
    let (a, b) = (
        TcpStream::connect(("127.0.0.1", ports.blob)).unwrap(),
        TcpStream::connect(("127.0.0.1", ports.blob)).unwrap(),
    );
    // The server accepts connections in order; poll until the two held ones have taken the permits, then the next is over the cap.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut seen = Vec::new();
    loop {
        let mut third = TcpStream::connect(("127.0.0.1", ports.blob)).unwrap();
        third
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        third
            .write_all(b"HEAD /blob/x HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n")
            .unwrap();
        let st = read_response(&mut BufReader::new(third), true)
            .map(|r| r.status)
            .map_err(|e| e.to_string());
        seen.push(format!("{st:?}"));
        if st == Ok(503) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the cap of 2 never produced a 503; answers seen: {seen:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    drop((a, b));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if try_request(ports.blob, "HEAD", "/blob/x", &[], b"").is_ok_and(|r| r.status == 404) {
            break;
        }
        assert!(Instant::now() < deadline, "the cap never freed up");
        std::thread::sleep(Duration::from_millis(50));
    }
    srv.kill();
}

#[test]
fn a_second_server_on_one_blob_directory_refuses_to_start() {
    let dir = scratch("twoservers");
    let first = Server::open(Ports::new(), &dir);
    let second = Ports::new();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
    cmd.args([
        second.http.to_string(),
        second.resp.to_string(),
        second.pg.to_string(),
    ])
    .env_clear()
    .env("IOTADB_DATA_DIR", &dir)
    .env("IOTADB_BLOB_PORT", second.blob.to_string())
    .env(
        "IOTADB_ALLOW_UNAUTHENTICATED",
        "i-understand-every-face-is-open",
    )
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let code = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st.code();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("a second server on the same data directory started");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_ne!(code, Some(0), "the second server must exit with an error");
    first.kill();
}

#[test]
fn accept_failures_do_not_end_the_server() {
    // The server runs under a low open-file limit and is handed more connections than it can accept: accept fails with EMFILE.
    // It must log and carry on (it used to exit, taking every face with it), and answer again once the load is gone.
    let dir = scratch("emfile");
    let ports = Ports::new();
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg("ulimit -n 64; exec \"$0\" \"$@\"")
        .arg(env!("CARGO_BIN_EXE_iotadb-server"))
        .args([
            ports.http.to_string(),
            ports.resp.to_string(),
            ports.pg.to_string(),
        ])
        .env_clear()
        .env("IOTADB_DATA_DIR", &dir)
        .env("IOTADB_BLOB_PORT", ports.blob.to_string())
        .env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", ports.blob)).is_err() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the server did not start under a 64-file limit"
        );
        assert!(Instant::now() < deadline, "no listener");
        std::thread::sleep(Duration::from_millis(50));
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], ports.blob));
    let held: Vec<TcpStream> = (0..150)
        .filter_map(|_| TcpStream::connect_timeout(&addr, Duration::from_millis(200)).ok())
        .collect();
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the server exited when accept failed"
    );
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if try_request(ports.blob, "HEAD", "/blob/x", &[], b"").is_ok_and(|r| r.status == 404) {
            break;
        }
        assert!(child.try_wait().unwrap().is_none(), "the server exited");
        assert!(Instant::now() < deadline, "the server never answered again");
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();
}

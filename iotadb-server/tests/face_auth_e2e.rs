//! Every listener face of the REAL server process refuses an unauthenticated connection by default, serves an
//! authenticated one, binds loopback by default, and cannot be opened up by accident. Each refusal has a control:
//! the same server started with the explicit opt-in serves the same unauthenticated request.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use kleis::{CreateKeyMeta, CredentialStore};

const TENANT: &str = "acme";
const ACK: &str = "i-understand-every-face-is-open";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".test-data")
        .join(format!("face-auth-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// A kleis directory holding one key with the access scope; the store is closed again so the server can lock it.
fn kleis_dir_with_key(dir: &Path) -> String {
    let mut store = CredentialStore::open(dir).unwrap();
    let meta = CreateKeyMeta {
        owner_sub: "svc".into(),
        scopes: vec!["iotadb:access".into()],
        ..CreateKeyMeta::default()
    };
    store
        .create_with_meta(TENANT, "svc", "test", None, 1, meta)
        .unwrap()
        .key
}

struct Server {
    child: Child,
    http: u16,
    resp: u16,
    pg: u16,
    banner: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// `env` is the whole configuration the server sees on top of a data directory; nothing is inherited from the test runner.
    fn start(tag: &str, env: &[(&str, &str)]) -> Server {
        let (http, resp, pg) = (free_port(), free_port(), free_port());
        let data = scratch(tag);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.args([http.to_string(), resp.to_string(), pg.to_string()])
            .env_clear()
            .env("IOTADB_DATA_DIR", data.join("data"))
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn iotadb-server");
        let mut out = BufReader::new(child.stdout.take().unwrap());
        // The banner ends with the PG line; read up to it.
        let mut banner = String::new();
        loop {
            let mut line = String::new();
            let n = out.read_line(&mut line).unwrap();
            assert!(n > 0, "iotadb-server exited before its banner: {banner}");
            banner.push_str(&line);
            if line.trim_start().starts_with("PLAN ") {
                break; // the last banner line
            }
        }
        // Keep draining so the server never blocks on a full pipe.
        std::thread::spawn(move || {
            let mut sink = Vec::new();
            let _ = out.get_mut().read_to_end(&mut sink);
        });
        let s = Server {
            child,
            http,
            resp,
            pg,
            banner,
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while TcpStream::connect(("127.0.0.1", s.http)).is_err() {
            assert!(Instant::now() < deadline, "iotadb-server did not listen");
            std::thread::sleep(Duration::from_millis(50));
        }
        s
    }
}

/// Run the server and report how it exited (it must refuse to start for these configurations).
fn exit_code(env: &[(&str, &str)]) -> Option<i32> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
    let data = scratch("refuse");
    cmd.args([
        free_port().to_string(),
        free_port().to_string(),
        free_port().to_string(),
    ])
    .env_clear()
    .env("IOTADB_DATA_DIR", data.join("data"))
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            return st.code();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None; // it started: the caller asserts on this
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn http_get(port: u16, path: &str, bearer: Option<&str>) -> u16 {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let auth = bearer
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: x\r\n{auth}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    buf.split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0)
}

fn http_get_root(port: u16, bearer: Option<&str>) -> u16 {
    http_get(port, "/", bearer)
}

fn http_get_body(port: u16, path: &str, bearer: Option<&str>) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let auth = bearer
        .map(|k| format!("Authorization: Bearer {k}\r\n"))
        .unwrap_or_default();
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: x\r\n{auth}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut buf = String::new();
    let _ = s.read_to_string(&mut buf);
    buf
}

fn resp_cmd(s: &mut TcpStream, args: &[&str]) -> String {
    let mut req = format!("*{}\r\n", args.len());
    for a in args {
        req.push_str(&format!("${}\r\n{a}\r\n", a.len()));
    }
    s.write_all(req.as_bytes()).unwrap();
    let mut buf = [0u8; 512];
    let n = s.read(&mut buf).unwrap_or(0);
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

fn pg_startup(s: &mut TcpStream) -> Vec<u8> {
    let mut body = 196608i32.to_be_bytes().to_vec();
    body.extend(b"user\0iotadb\0database\0iotadb\0\0");
    let mut m = ((body.len() + 4) as i32).to_be_bytes().to_vec();
    m.extend(body);
    s.write_all(&m).unwrap();
    let mut buf = [0u8; 512];
    let n = s.read(&mut buf).unwrap_or(0);
    buf[..n].to_vec()
}

fn pg_password(s: &mut TcpStream, pw: &str) -> Vec<u8> {
    let mut body = pw.as_bytes().to_vec();
    body.push(0);
    let mut m = vec![b'p'];
    m.extend(((body.len() + 4) as i32).to_be_bytes());
    m.extend(body);
    s.write_all(&m).unwrap();
    let mut buf = [0u8; 512];
    let n = s.read(&mut buf).unwrap_or(0);
    buf[..n].to_vec()
}

fn secured(tag: &str) -> (Server, String) {
    let kdir = scratch(&format!("{tag}-kleis"));
    let key = kleis_dir_with_key(&kdir);
    let s = Server::start(
        tag,
        &[
            ("IOTADB_KLEIS_DIR", kdir.to_str().unwrap()),
            ("IOTADB_AUTH_TENANT", TENANT),
        ],
    );
    (s, key)
}

#[test]
fn every_face_refuses_an_unauthenticated_connection_by_default() {
    let (s, _key) = secured("refuse-all");
    // HTTP: GET / was the audit's 200-with-no-credentials.
    assert_eq!(http_get_root(s.http, None), 401);
    assert_eq!(http_get_root(s.http, Some("not-a-key")), 401);
    // RESP2: a command before AUTH is refused, and so is a wrong key.
    let mut r = TcpStream::connect(("127.0.0.1", s.resp)).unwrap();
    assert!(resp_cmd(&mut r, &["SET", "k", "v"]).starts_with("-NOAUTH"));
    let mut r = TcpStream::connect(("127.0.0.1", s.resp)).unwrap();
    assert!(resp_cmd(&mut r, &["AUTH", "not-a-key"]).starts_with("-WRONGPASS"));
    // Postgres wire: asked for a password, and a wrong one is a FATAL 28P01 with no session.
    let mut p = TcpStream::connect(("127.0.0.1", s.pg)).unwrap();
    let ask = pg_startup(&mut p);
    assert_eq!(&ask[..1], b"R");
    assert_eq!(
        &ask[5..9],
        &3i32.to_be_bytes(),
        "AuthenticationCleartextPassword"
    );
    let bad = pg_password(&mut p, "not-a-key");
    assert!(bad.starts_with(b"E") && bad.windows(5).any(|w| w == b"28P01"));
}

#[test]
fn an_authenticated_request_succeeds_on_every_face() {
    let (s, key) = secured("accept-all");
    assert_eq!(http_get_root(s.http, Some(&key)), 200);
    let mut r = TcpStream::connect(("127.0.0.1", s.resp)).unwrap();
    assert_eq!(resp_cmd(&mut r, &["AUTH", &key]), "+OK\r\n");
    assert_eq!(resp_cmd(&mut r, &["SET", "k", "v"]), "+OK\r\n");
    assert_eq!(resp_cmd(&mut r, &["GET", "k"]), "$1\r\nv\r\n");
    let mut p = TcpStream::connect(("127.0.0.1", s.pg)).unwrap();
    assert_eq!(&pg_startup(&mut p)[..1], b"R");
    let ok = pg_password(&mut p, &key);
    assert_eq!(ok[0], b'R');
    assert_eq!(*ok.last().unwrap(), b'I', "authenticated, ReadyForQuery");
}

/// Negative control: with the explicit opt-in the SAME unauthenticated requests are served, so the refusals
/// above are the guard's doing.
#[test]
fn control_the_explicit_opt_in_serves_the_same_unauthenticated_requests() {
    let s = Server::start("open", &[("IOTADB_ALLOW_UNAUTHENTICATED", ACK)]);
    assert_eq!(http_get_root(s.http, None), 200);
    let mut r = TcpStream::connect(("127.0.0.1", s.resp)).unwrap();
    assert_eq!(resp_cmd(&mut r, &["SET", "k", "v"]), "+OK\r\n");
    let mut p = TcpStream::connect(("127.0.0.1", s.pg)).unwrap();
    let hello = pg_startup(&mut p);
    assert_eq!(hello[0], b'R');
    assert_eq!(
        &hello[5..9],
        &0i32.to_be_bytes(),
        "AuthenticationOk with no password round-trip"
    );
    // And it says so, loudly, in the banner.
    assert!(s.banner.contains("DISABLED"), "banner: {}", s.banner);
}

#[test]
fn the_default_bind_is_loopback_and_the_banner_says_so() {
    let (s, _key) = secured("bind-default");
    assert!(
        s.banner.contains("bind  :127.0.0.1"),
        "banner: {}",
        s.banner
    );
    assert!(
        s.banner.contains("(loopback)") && !s.banner.contains("NON-LOOPBACK"),
        "banner: {}",
        s.banner
    );
    assert!(s.banner.contains("AUTH  kleis"), "banner: {}", s.banner);
}

#[test]
fn the_server_refuses_to_start_unless_the_opt_ins_are_explicit() {
    let kdir = scratch("start-refuse-kleis");
    let _ = kleis_dir_with_key(&kdir);
    let kd = kdir.to_str().unwrap();
    let kleis = [("IOTADB_KLEIS_DIR", kd), ("IOTADB_AUTH_TENANT", TENANT)];
    let with = |extra: &[(&'static str, &'static str)]| {
        let mut v = kleis.to_vec();
        v.extend_from_slice(extra);
        v
    };
    // No authentication configured and no opt-in: refused (exit 2), not started open.
    assert_eq!(exit_code(&[]), Some(2));
    // Loose spellings of the opt-ins do not count.
    for v in ["1", "true", "yes", ""] {
        assert_eq!(
            exit_code(&[("IOTADB_ALLOW_UNAUTHENTICATED", v)]),
            Some(2),
            "{v:?}"
        );
    }
    // Listening on the network needs the exact address acknowledged.
    assert_eq!(exit_code(&with(&[("IOTADB_BIND", "0.0.0.0")])), Some(2));
    // A malformed metrics port is refused at startup, not ignored.
    assert_eq!(
        exit_code(&with(&[("IOTADB_METRICS_PORT", "not-a-port")])),
        Some(2)
    );
    // Open AND on the network is refused even with both acknowledgements.
    assert_eq!(
        exit_code(&[
            ("IOTADB_BIND", "0.0.0.0"),
            ("IOTADB_ALLOW_NON_LOOPBACK_BIND", "0.0.0.0"),
            ("IOTADB_ALLOW_UNAUTHENTICATED", ACK)
        ]),
        Some(2)
    );
    // Control: the correctly acknowledged non-loopback bind starts (exit_code reports None for "still running").
    assert_eq!(
        exit_code(&with(&[
            ("IOTADB_BIND", "0.0.0.0"),
            ("IOTADB_ALLOW_NON_LOOPBACK_BIND", "0.0.0.0")
        ])),
        None
    );
}

fn wait_for(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(Instant::now() < deadline, "nothing listened on port {port}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The dedicated metrics listener (IOTADB_METRICS_PORT) is the same authenticated face as the
/// rest: no key is 401, a key is 200, and it serves only the operational endpoints - not the API.
#[test]
fn the_metrics_listener_is_authenticated_and_serves_only_operations() {
    let kdir = scratch("metrics-kleis");
    let key = kleis_dir_with_key(&kdir);
    let metrics = free_port();
    let m = metrics.to_string();
    let _s = Server::start(
        "metrics",
        &[
            ("IOTADB_KLEIS_DIR", kdir.to_str().unwrap()),
            ("IOTADB_AUTH_TENANT", TENANT),
            ("IOTADB_METRICS_PORT", &m),
        ],
    );
    wait_for(metrics);
    assert_eq!(http_get(metrics, "/metrics", None), 401);
    assert_eq!(http_get(metrics, "/metrics", Some("not-a-key")), 401);
    assert_eq!(http_get(metrics, "/metrics", Some(&key)), 200);
    let body = http_get_body(metrics, "/metrics", Some(&key));
    assert!(body.contains("iotadb_build_info"), "body: {body}");
    // It is a metrics port, not a second API face: a lake route is not served there, even with a key.
    assert_eq!(http_get(metrics, "/lake/search", Some(&key)), 404);
}

/// Negative control: with the explicit opt-in the metrics listener serves anonymously, so the 401
/// above is the gate's doing.
#[test]
fn control_the_metrics_listener_is_open_only_with_the_explicit_opt_in() {
    let metrics = free_port();
    let m = metrics.to_string();
    let _s = Server::start(
        "metrics-open",
        &[
            ("IOTADB_ALLOW_UNAUTHENTICATED", ACK),
            ("IOTADB_METRICS_PORT", &m),
        ],
    );
    wait_for(metrics);
    assert_eq!(http_get(metrics, "/metrics", None), 200);
}

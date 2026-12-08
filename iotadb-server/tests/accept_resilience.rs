//! Items 239 + 241 against the REAL server process: an accept failure on the RESP or PG-wire
//! listener must not end the server (it used to exit 101 and take HTTP, the blob face and every
//! other face with it), and the accept-error log must not flood while descriptors stay exhausted.
//!
//! The server runs under `ulimit -n 64` and is handed more connections than it can accept, so
//! `accept()` really returns EMFILE. It must stay alive, write a bounded number of lines, and answer
//! again on both wire faces once the load is gone.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".test-data")
        .join(format!("accept-resilience-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// A RESP2 `PING` on an open connection; the reply is `+PONG\r\n`.
fn resp_ping(port: u16) -> Option<Vec<u8>> {
    let mut s = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(500),
    )
    .ok()?;
    s.set_read_timeout(Some(Duration::from_millis(2000))).ok()?;
    s.write_all(b"*1\r\n$4\r\nPING\r\n").ok()?;
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).ok()?;
    Some(buf[..n].to_vec())
}

/// The accept-error lines the guard writes (the first failure, the periodic "still failing" line and
/// the "recovered" line). The server's own startup banner also contains the word "accept", so the
/// filter names the three shapes rather than the word.
fn accept_error_lines(log: &str) -> usize {
    log.lines()
        .filter(|l| {
            l.contains("accept failed")
                || l.contains("accept still failing")
                || l.contains("accept recovered")
        })
        .count()
}

/// The status code of one plain HTTP/1.1 GET (0 when the reply cannot be read).
fn http_status(port: u16, path: &str) -> Option<u16> {
    let mut s = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(500),
    )
    .ok()?;
    s.set_read_timeout(Some(Duration::from_millis(2000))).ok()?;
    write!(
        s,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut buf = [0u8; 128];
    let n = s.read(&mut buf).ok()?;
    std::str::from_utf8(&buf[..n])
        .ok()?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn enc32(n: i32) -> [u8; 4] {
    n.to_be_bytes()
}

/// A real PG v3 StartupMessage, then the reply's first byte (`R`, AuthenticationOk).
fn pg_startup(port: u16) -> Option<u8> {
    let mut s = TcpStream::connect_timeout(
        &SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(500),
    )
    .ok()?;
    s.set_read_timeout(Some(Duration::from_millis(2000))).ok()?;
    let mut body = enc32(196_608).to_vec();
    for (k, v) in [("user", "iotadb"), ("database", "iotadb")] {
        body.extend_from_slice(k.as_bytes());
        body.push(0);
        body.extend_from_slice(v.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut msg = enc32(body.len() as i32 + 4).to_vec();
    msg.extend(body);
    s.write_all(&msg).ok()?;
    let mut buf = [0u8; 64];
    let n = s.read(&mut buf).ok()?;
    if n == 0 {
        None
    } else {
        Some(buf[0])
    }
}

#[test]
fn an_accept_failure_neither_ends_the_server_nor_floods_the_log() {
    let dir = scratch("emfile");
    let stderr_path = dir.join("server.stderr");
    let http = common::free_port();
    let resp = common::free_port();
    let pg = common::free_port();
    let blob = common::free_port();

    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let mut child: Child = Command::new("/bin/sh")
        .arg("-c")
        .arg("ulimit -n 64; exec \"$0\" \"$@\"")
        .arg(env!("CARGO_BIN_EXE_iotadb-server"))
        .args([http.to_string(), resp.to_string(), pg.to_string()])
        .env_clear()
        .env("IOTADB_DATA_DIR", &dir)
        .env("IOTADB_BLOB_PORT", blob.to_string())
        .env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .unwrap();

    // Wait for the RESP listener (the face under test).
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", resp)).is_err() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the server did not start under a 64-file limit"
        );
        assert!(Instant::now() < deadline, "no RESP listener");
        std::thread::sleep(Duration::from_millis(50));
    }

    // More connections than the process has descriptors for: accept() fails with EMFILE on both wire faces.
    let mut held = Vec::new();
    for _ in 0..150 {
        if let Ok(s) = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], resp)),
            Duration::from_millis(200),
        ) {
            held.push(s);
        }
    }
    for _ in 0..150 {
        if let Ok(s) = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], pg)),
            Duration::from_millis(200),
        ) {
            held.push(s);
        }
    }

    // Five seconds of exhaustion: the server must still be running, and the log must not flood.
    let exhausted_for = Duration::from_secs(5);
    let until = Instant::now() + exhausted_for;
    while Instant::now() < until {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the server exited when accept failed on a wire face"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        child.try_wait().unwrap().is_none(),
        "the server exited when accept failed on a wire face"
    );

    // 241: at most one line per listener per 10 s (plus the first and the clearing line each), so a
    // handful of lines in five seconds — not the ~10-per-second-per-listener flood.
    let log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    let accept_lines = accept_error_lines(&log);
    assert!(
        accept_lines > 0,
        "the flood never happened: no accept failure was logged, so this row proves nothing.\n{log}"
    );
    assert!(
        accept_lines < 20,
        "the accept-error log flooded: {accept_lines} lines in {:?}\n{log}",
        exhausted_for
    );

    // 239: the load goes away and every face answers again — none of the listeners was torn down.
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let pong = resp_ping(resp);
        let auth = pg_startup(pg);
        let http_code = http_status(http, "/version");
        let blob_code = http_status(blob, &format!("/blob/{}", "0".repeat(64)));
        if pong.as_deref() == Some(&b"+PONG\r\n"[..])
            && auth == Some(b'R')
            && http_code == Some(200)
            && blob_code == Some(404)
        {
            break;
        }
        assert!(child.try_wait().unwrap().is_none(), "the server exited");
        assert!(
            Instant::now() < deadline,
            "a face never answered again (RESP {pong:?}, PG {auth:?}, HTTP {http_code:?}, blob {blob_code:?})"
        );
        std::thread::sleep(Duration::from_millis(200));
    }

    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_healthy_server_writes_no_accept_lines() {
    // The control: with no exhaustion there is nothing to rate-limit and nothing to recover from.
    let dir = scratch("healthy");
    let http = common::free_port();
    let resp = common::free_port();
    let pg = common::free_port();
    let blob = common::free_port();
    let stderr_path = dir.join("server.stderr");
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_iotadb-server"))
        .args([http.to_string(), resp.to_string(), pg.to_string()])
        .env_clear()
        .env("IOTADB_DATA_DIR", &dir)
        .env("IOTADB_BLOB_PORT", blob.to_string())
        .env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", resp)).is_err() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the server did not start"
        );
        assert!(Instant::now() < deadline, "no RESP listener");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        resp_ping(resp).as_deref(),
        Some(&b"+PONG\r\n"[..]),
        "RESP answers"
    );
    assert_eq!(
        pg_startup(pg),
        Some(b'R'),
        "the PG wire completes a startup"
    );
    std::thread::sleep(Duration::from_millis(300));
    let log = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert_eq!(
        accept_error_lines(&log),
        0,
        "no accept failure, no line\n{log}"
    );
    let _ = child.kill();
    let _ = child.wait();
    let _ = std::fs::remove_dir_all(&dir);
}

/// N7: the mutation control for the row above. With the historical defect switched back on
/// (`IOTADB_MUTANT=resp-accept-fatal`) the server MUST end on an accept error -- that is exactly
/// what the fixed row proves it no longer does. Only a `mutants` build runs it:
/// `cargo test -p iotadb-server --features mutants --test accept_resilience`.
#[cfg(feature = "mutants")]
#[test]
fn the_resp_accept_fatal_mutant_ends_the_server() {
    let dir = scratch("mutant");
    let stderr_path = dir.join("server.stderr");
    let (http, resp, pg, blob) = (
        common::free_port(),
        common::free_port(),
        common::free_port(),
        common::free_port(),
    );
    let stderr_file = std::fs::File::create(&stderr_path).unwrap();
    let mut child: Child = Command::new("/bin/sh")
        .arg("-c")
        .arg("ulimit -n 64; exec \"$0\" \"$@\"")
        .arg(env!("CARGO_BIN_EXE_iotadb-server"))
        .args([http.to_string(), resp.to_string(), pg.to_string()])
        .env_clear()
        .env("IOTADB_DATA_DIR", &dir)
        .env("IOTADB_BLOB_PORT", blob.to_string())
        .env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        )
        .env("IOTADB_MUTANT", "resp-accept-fatal")
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", resp)).is_err() {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the server did not start"
        );
        assert!(Instant::now() < deadline, "no RESP listener");
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut held = Vec::new();
    for _ in 0..150 {
        if let Ok(s) = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], resp)),
            Duration::from_millis(200),
        ) {
            held.push(s);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "the mutant did not reproduce the defect: the server is still alive"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        !status.success(),
        "the mutant must end the server as the old defect did: {status:?}"
    );
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}

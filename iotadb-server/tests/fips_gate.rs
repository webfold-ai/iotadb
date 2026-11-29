//! The FIPS gate: the **compiled server**, in every mode, with and without TLS.
//!
//! Building the FIPS-enabled binary is not the gate. The gate is that the binary behaves:
//!
//! * `IOTADB_FIPS=required` **refuses to start** when the module is not in the build (the
//!   "without the supported provider/runtime" case), and when no certificate is configured (a
//!   plaintext remote face is not an approved boundary);
//! * `IOTADB_FIPS=required` **does** start, and serve TLS, when the module is in the build and
//!   a certificate is configured;
//! * an **unknown** mode is an error, never a downgrade;
//! * `permitted` and `off` run, and the banner says exactly what is and is not validated;
//! * a TLS face answers a TLS client and refuses a plaintext one;
//! * the MQTT client refuses to talk to a server that is not speaking TLS, when it was asked to
//!   speak TLS.
//!
//! # What this is and is not
//!
//! These tests are **boundary enforcement** evidence: they show that the server refuses to run
//! outside a boundary it cannot hold, and that it reports what it is doing. They are **not**
//! certification evidence: a CMVP certificate is issued against a module version, a source tree
//! and a platform, and none of that is decided by a test in this repository. `docs/FIPS.md`
//! states the remaining gap precisely.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// A free TCP port.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("a free port")
        .local_addr()
        .expect("the local address")
        .port()
}

/// A scratch directory under the package's `.test-data`.
fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".test-data")
        .join(format!("fips-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).expect("the scratch directory");
    p
}

/// What a server run did.
#[derive(Debug)]
struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Run {
    fn failed(&self) -> bool {
        !matches!(self.code, Some(0))
    }
}

/// Start the server and wait for it to exit (or for it to be ready).
fn run_to_exit(env: &[(&str, &str)], seconds: u64) -> Run {
    let (http, resp, pg) = (free_port(), free_port(), free_port());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
    cmd.env("IOTADB_ALLOW_UNAUTHENTICATED", "i-understand-every-face-is-open")
        .env("IOTADB_EPHEMERAL", "1")
        .env_remove("IOTADB_DATA_DIR")
        .args([http.to_string(), resp.to_string(), pg.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child: Child = cmd.spawn().expect("the server starts");
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        match child.try_wait().expect("the child is waited for") {
            Some(status) => {
                let mut out = String::new();
                let mut err = String::new();
                if let Some(mut s) = child.stdout.take() {
                    use std::io::Read;
                    let _ = s.read_to_string(&mut out);
                }
                if let Some(mut s) = child.stderr.take() {
                    use std::io::Read;
                    let _ = s.read_to_string(&mut err);
                }
                return Run {
                    code: status.code(),
                    stdout: out,
                    stderr: err,
                };
            }
            None => {
                if Instant::now() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("the server did not exit within {seconds}s");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// A running server, with the ports it bound.
struct Server {
    child: Child,
    http: u16,
    resp: u16,
}

impl Server {
    fn start(env: &[(&str, &str)]) -> Server {
        let (http, resp, pg) = (free_port(), free_port(), free_port());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.env("IOTADB_ALLOW_UNAUTHENTICATED", "i-understand-every-face-is-open")
            .env("IOTADB_EPHEMERAL", "1")
            .env_remove("IOTADB_DATA_DIR")
            .args([http.to_string(), resp.to_string(), pg.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child: Child = cmd.spawn().expect("the server starts");
        // Wait for the RESP face to answer a PING.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(status) = child.try_wait().expect("the child is waited for") {
                panic!("the server exited early: {status}");
            }
            if tcp_answers_ping(resp) {
                break;
            }
            assert!(Instant::now() < deadline, "the server did not start");
            std::thread::sleep(Duration::from_millis(50));
        }
        Server { child, http, resp }
    }

    /// Stop the server and return what it printed.
    fn banner(mut self) -> String {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let mut out = String::new();
        if let Some(mut s) = self.child.stdout.take() {
            use std::io::Read;
            let _ = s.read_to_string(&mut out);
        }
        out
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A plaintext RESP PING.
fn tcp_answers_ping(port: u16) -> bool {
    use std::io::{Read, Write};
    let Ok(mut stream) = std::net::TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    if stream.write_all(b"*1\r\n$4\r\nPING\r\n").is_err() {
        return false;
    }
    let mut buf = [0u8; 64];
    match stream.read(&mut buf) {
        Ok(n) => String::from_utf8_lossy(&buf[..n]).starts_with("+PONG"),
        Err(_) => false,
    }
}

/// A self-signed certificate for the TLS faces, written as PEM files.
fn write_certificate(dir: &Path) -> (PathBuf, PathBuf) {
    let key = rcgen::generate_simple_self_signed(vec![
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ])
    .expect("a self-signed certificate");
    let cert_path = dir.join("server-cert.pem");
    let key_path = dir.join("server-key.pem");
    std::fs::write(&cert_path, key.cert.pem()).expect("the certificate is written");
    std::fs::write(&key_path, key.key_pair.serialize_pem()).expect("the key is written");
    (cert_path, key_path)
}

#[test]
fn an_unknown_mode_is_refused_and_never_downgraded() {
    for value in ["requried", "1", "true", "on", "REQUIRED!"] {
        let run = run_to_exit(&[("IOTADB_FIPS", value)], 30);
        assert!(
            run.failed(),
            "IOTADB_FIPS={value} must not start the server: {run:?}"
        );
        assert!(
            run.stderr.contains("FIPS mode") || run.stderr.contains("not a FIPS mode"),
            "IOTADB_FIPS={value}: the refusal must name the mode vocabulary, got: {}",
            run.stderr
        );
    }
}

#[test]
fn required_mode_refuses_to_serve_a_plaintext_face() {
    let run = run_to_exit(&[("IOTADB_FIPS", "required")], 30);
    assert!(run.failed(), "required mode must not start without TLS: {run:?}");
    assert!(
        run.stderr.contains("FIPS")
            || run.stderr.contains("validated module")
            || run.stderr.contains("plaintext"),
        "the refusal must say why: {}",
        run.stderr
    );
}

#[test]
fn permitted_mode_runs_and_reports_what_is_not_validated() {
    let server = Server::start(&[("IOTADB_FIPS", "permitted")]);
    let banner = server.banner();
    assert!(
        banner.contains("mode=permitted"),
        "the banner must state the mode: {banner}"
    );
    assert!(
        banner.contains("validated="),
        "the banner must state whether the module is validated: {banner}"
    );
}

#[test]
fn off_mode_runs_and_says_so() {
    let server = Server::start(&[("IOTADB_FIPS", "off")]);
    let banner = server.banner();
    assert!(banner.contains("mode=off"), "the banner must state the mode: {banner}");
}

#[cfg(feature = "fips")]
#[tokio::test]
async fn required_mode_with_the_module_and_a_certificate_serves_tls() {
    let dir = scratch("required-tls");
    let (cert, key) = write_certificate(&dir);
    let server = Server::start(&[
        ("IOTADB_FIPS", "required"),
        ("IOTADB_TLS_CERT", cert.to_str().expect("the certificate path")),
        ("IOTADB_TLS_KEY", key.to_str().expect("the key path")),
    ]);

    // A TLS client answers on the RESP face.
    let cert_pem = std::fs::read(&cert).expect("the certificate is readable");
    let mut roots = rustls::RootCertStore::empty();
    for c in rustls_pemfile::certs(&mut std::io::BufReader::new(cert_pem.as_slice())) {
        roots.add(c.expect("a certificate")).expect("the root is added");
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = rustls::pki_types::ServerName::try_from("localhost").expect("the name");
    let stream = TcpStream::connect(("127.0.0.1", server.resp))
        .await
        .expect("the connection");
    let mut tls = connector
        .connect(name, stream)
        .await
        .expect("the TLS handshake completes");
    tls.write_all(b"*1\r\n$4\r\nPING\r\n").await.expect("the write");
    let mut buf = [0u8; 64];
    let n = tls.read(&mut buf).await.expect("the read");
    assert!(
        String::from_utf8_lossy(&buf[..n]).starts_with("+PONG"),
        "the TLS face answered {:?}",
        String::from_utf8_lossy(&buf[..n])
    );
}

#[cfg(feature = "fips")]
#[tokio::test]
async fn a_plaintext_client_cannot_talk_to_a_tls_face() {
    let dir = scratch("plaintext-client");
    let (cert, key) = write_certificate(&dir);
    let server = Server::start(&[
        ("IOTADB_FIPS", "required"),
        ("IOTADB_TLS_CERT", cert.to_str().expect("the certificate path")),
        ("IOTADB_TLS_KEY", key.to_str().expect("the key path")),
    ]);
    // The plaintext client connects (the TCP accept succeeds) but the face never answers: the
    // handshake needs a ClientHello, and a PING is not one.
    assert!(
        !tcp_answers_ping(server.resp),
        "a plaintext client must not be answered by a TLS face"
    );
}

#[tokio::test]
async fn the_mqtt_client_refuses_a_server_that_does_not_speak_tls() {
    // A plain TCP listener that says nothing: the MQTT client was asked to speak TLS, so the
    // handshake must fail rather than fall back to plaintext.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("a listener");
    let port = listener.local_addr().expect("the address").port();
    tokio::spawn(async move {
        let mut accepted = listener.accept().await;
        if let Ok((stream, _)) = accepted.as_mut() {
            let mut stream = stream;
            let _ = stream.write_all(b"not a tls handshake\r\n").await;
            let _ = stream.flush().await;
        }
    });
    let opts = iotadb::mqtt::MqttOptions::new("fips-gate", "127.0.0.1", port).with_tls_ca(
        b"-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n".to_vec(),
    );
    let err = match iotadb::mqtt::MqttClient::connect(opts).await {
        Ok(_) => panic!("the TLS handshake must fail"),
        Err(e) => e,
    };
    assert!(
        matches!(err, iotadb::mqtt::MqttError::Tls(_)),
        "the MQTT client must fail in the TLS path, got: {err}"
    );
}

#[test]
fn the_installed_provider_offers_no_unapproved_algorithm() {
    // The policy is executable: the provider iotaDB installs in a FIPS mode carries no
    // non-approved cipher suite and no non-approved key-exchange group.
    let provider = iotadb::fips::provider(iotadb::fips::Mode::Permitted).expect("the provider");
    for cs in &provider.cipher_suites {
        let name = cs.suite().as_str().unwrap_or("UNKNOWN");
        assert!(
            !name.contains("CHACHA20"),
            "a non-approved cipher suite survived the policy: {name}"
        );
    }
    for kx in &provider.kx_groups {
        let name = kx.name().as_str().unwrap_or("UNKNOWN");
        assert!(
            !name.eq_ignore_ascii_case("X25519"),
            "a non-approved key-exchange group survived the policy: {name}"
        );
    }
}

//! The posting face through the REAL server process: write over HTTP, SIGKILL the process, start a new one on the same
//! data directory, and ask the same question. The control runs the identical scenario against a RAM-only server and
//! must lose the data, so the durable assertion is shown to be able to fail.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use iotadb::http_stack::{Client, StatusCode};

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
        .join(format!("posting-server-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

struct Server {
    child: Child,
    base: String,
}

impl Server {
    /// Start `iotadb-server` with the given data directory (or RAM-only when `None`) and wait until it answers.
    async fn start(data_dir: Option<&Path>) -> Server {
        let (http, resp, pg) = (free_port(), free_port(), free_port());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        );
        cmd.args([http.to_string(), resp.to_string(), pg.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match data_dir {
            Some(d) => cmd.env("IOTADB_DATA_DIR", d).env_remove("IOTADB_EPHEMERAL"),
            None => cmd
                .env("IOTADB_EPHEMERAL", "1")
                .env_remove("IOTADB_DATA_DIR"),
        };
        let mut child = cmd.spawn().expect("spawn iotadb-server");
        let base = format!("http://127.0.0.1:{http}");
        let client = Client::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("iotadb-server exited early: {status}");
            }
            if let Ok(r) = client.get(format!("{base}/")).send().await {
                if r.status() == StatusCode::OK {
                    break;
                }
            }
            assert!(Instant::now() < deadline, "iotadb-server did not start");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Server { child, base }
    }

    /// SIGKILL: no clean shutdown, no flush hook, exactly a crash.
    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

const DOCS: &str = "{\"id\":1,\"text\":\"the quick brown fox\",\"payload\":\"{\\\"url\\\":\\\"https://a.example/\\\"}\"}\n\
{\"id\":2,\"text\":\"the lazy dog sleeps\",\"payload\":\"b\"}\n\
{\"id\":3,\"text\":\"quick foxes are quick quick\",\"payload\":\"c \\u00e9\\n\"}\n";

/// Write, SIGKILL, restart on the same directory (or RAM-only), return `(before, after)` of the same ranked query.
async fn scenario(data_dir: Option<&Path>) -> (String, (StatusCode, String)) {
    let client = Client::new();
    let a = Server::start(data_dir).await;
    let ingest = client
        .post(format!("{}/pages/posting/ingest", a.base))
        .body(DOCS)
        .send()
        .await
        .unwrap();
    assert_eq!(ingest.status(), StatusCode::OK);
    // An upsert, a delete and a second table, so replay has more than one record kind to get right.
    client
        .post(format!("{}/pages/posting/ingest", a.base))
        .body("{\"id\":2,\"text\":\"a quick replacement\",\"payload\":\"b2\"}\n")
        .send()
        .await
        .unwrap();
    client
        .post(format!("{}/pages/posting/delete", a.base))
        .body("{\"id\":1}\n")
        .send()
        .await
        .unwrap();
    client
        .post(format!("{}/other/posting/ingest", a.base))
        .body("{\"id\":9,\"text\":\"elsewhere\"}\n")
        .send()
        .await
        .unwrap();
    let before = client
        .get(format!("{}/pages/bm25?q=quick&k=10", a.base))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        before.lines().count(),
        2,
        "docs 3 and 2 match before the crash: {before}"
    );
    a.kill();

    let b = Server::start(data_dir).await;
    let r = client
        .get(format!("{}/pages/bm25?q=quick&k=10", b.base))
        .send()
        .await
        .unwrap();
    let after = (r.status(), r.text().await.unwrap());
    b.kill();
    (before, after)
}

#[tokio::test]
async fn posting_documents_survive_sigkill_and_a_restart_and_rank_the_same() {
    let dir = scratch("durable");
    let (before, (status, after)) = scenario(Some(&dir)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        after, before,
        "the same query ranks the same documents with the same scores and payloads"
    );
    assert!(
        after.lines().next().unwrap().starts_with("{\"id\":3,"),
        "{after}"
    );
    assert!(
        after.contains("\"payload\":\"b2\""),
        "the upsert survived: {after}"
    );
    assert!(!after.contains("\"id\":1,"), "the delete survived: {after}");
    let _ = std::fs::remove_dir_all(dir);
}

/// The control: the identical scenario on a RAM-only server. If this ever starts passing the assertion above, the
/// durable test has stopped testing durability.
#[tokio::test]
async fn control_a_ram_only_server_loses_the_documents_in_the_same_scenario() {
    let (before, (status, after)) = scenario(None).await;
    assert_ne!(after, before);
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "the table is gone after the crash: {after}"
    );
}

#[tokio::test]
async fn a_damaged_journal_stops_the_server_instead_of_starting_empty() {
    let dir = scratch("damaged");
    {
        let client = Client::new();
        let a = Server::start(Some(&dir)).await;
        for i in 0..3 {
            let r = client
                .post(format!("{}/pages/posting/ingest", a.base))
                .body(format!("{{\"id\":{i},\"text\":\"document number {i}\"}}\n"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
            r.text().await.unwrap();
        }
        a.kill();
    }
    // Flip a byte inside the FIRST record's payload (not the tail): a mid-file CRC failure, not a torn write.
    let path = dir.join("posting.log");
    let mut bytes = std::fs::read(&path).unwrap();
    let at = bytes.len() / 6;
    bytes[at] ^= 0xFF;
    std::fs::write(&path, &bytes).unwrap();

    let (http, resp, pg) = (free_port(), free_port(), free_port());
    let mut child = Command::new(env!("CARGO_BIN_EXE_iotadb-server"))
        .env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        )
        .args([http.to_string(), resp.to_string(), pg.to_string()])
        .env("IOTADB_DATA_DIR", &dir)
        .env_remove("IOTADB_EPHEMERAL")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let code = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status.code();
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("the server STARTED on a damaged journal instead of refusing it");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(
        code,
        Some(2),
        "a damaged journal is a startup error, not an empty store"
    );
    let _ = std::fs::remove_dir_all(dir);
}

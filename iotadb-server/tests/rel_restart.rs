//! The relation face (`/rel/*`) through the REAL server process: write over HTTP, SIGKILL, start a new process on
//! the same data directory, and ask the same questions. The control runs the identical scenario RAM-only and must
//! lose the relations, so the durable assertion is shown to be able to fail.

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
        .join(format!("rel-server-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

struct Server {
    child: Child,
    base: String,
}

impl Server {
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

    fn kill(mut self) {
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

async fn post(
    client: &Client,
    base: &str,
    path: &str,
    ns: &str,
    object: &str,
    relation: &str,
    subject: &str,
) -> (StatusCode, String) {
    let body = format!("{{\"ns\":\"{ns}\",\"object\":\"{object}\",\"relation\":\"{relation}\",\"subject\":\"{subject}\"}}");
    let r = client
        .post(format!("{base}{path}"))
        .body(body)
        .send()
        .await
        .unwrap();
    (r.status(), r.text().await.unwrap())
}

async fn allowed(client: &Client, base: &str, object: &str, relation: &str, subject: &str) -> bool {
    let (st, body) = post(
        client,
        base,
        "/rel/check",
        "acme",
        object,
        relation,
        subject,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    body.contains("\"allowed\":true")
}

/// Writes, SIGKILLs, restarts, and returns the answers to the same four questions before and after.
async fn scenario(data_dir: Option<&Path>) -> (Vec<bool>, Vec<bool>) {
    let client = Client::new();
    let a = Server::start(data_dir).await;
    for (o, r, s) in [
        ("doc:1", "viewer", "group:eng#member"),
        ("group:eng", "member", "user:ann"),
        ("doc:1", "viewer", "user:bob"),
        ("doc:1", "viewer", "user:zed"),
    ] {
        let (st, body) = post(&client, &a.base, "/rel/write", "acme", o, r, s).await;
        assert_eq!(st, StatusCode::OK, "{body}");
    }
    let (st, body) = post(
        &client,
        &a.base,
        "/rel/delete",
        "acme",
        "doc:1",
        "viewer",
        "user:zed",
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let ask = |base: String| {
        let client = Client::new();
        async move {
            vec![
                allowed(&client, &base, "doc:1", "viewer", "user:ann").await, // through the userset
                allowed(&client, &base, "doc:1", "viewer", "user:bob").await, // direct
                allowed(&client, &base, "doc:1", "viewer", "user:zed").await, // deleted
                allowed(&client, &base, "doc:1", "viewer", "user:eve").await, // never written
            ]
        }
    };
    let before = ask(a.base.clone()).await;
    assert_eq!(before, vec![true, true, false, false]);
    a.kill();
    let b = Server::start(data_dir).await;
    let after = ask(b.base.clone()).await;
    b.kill();
    (before, after)
}

#[tokio::test]
async fn relations_survive_sigkill_and_a_restart_including_the_deletion() {
    let dir = scratch("durable");
    let (before, after) = scenario(Some(&dir)).await;
    assert_eq!(
        after, before,
        "the same four questions get the same answers after a crash"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The control: the identical scenario on a RAM-only server. If this ever starts matching, the durable test has
/// stopped testing durability.
#[tokio::test]
async fn control_a_ram_only_server_loses_the_relations_in_the_same_scenario() {
    let (before, after) = scenario(None).await;
    assert_ne!(after, before);
    assert_eq!(after, vec![false, false, false, false]);
}

#[tokio::test]
async fn an_invalid_tuple_is_a_400_and_writes_nothing() {
    let dir = scratch("invalid");
    let client = Client::new();
    let a = Server::start(Some(&dir)).await;
    let (st, _) = post(
        &client,
        &a.base,
        "/rel/write",
        "acme",
        "doc:1",
        "viewer",
        "",
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(!allowed(&client, &a.base, "doc:1", "viewer", "").await);
    a.kill();
    let _ = std::fs::remove_dir_all(dir);
}

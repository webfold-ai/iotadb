//! The vector face (`/<table>/vector/ingest`, `/<table>/nearest`, `/<table>/k_nearest`) through the REAL server process: ingest over
//! HTTP, ask for nearest neighbours, SIGKILL, start a new process on the same data directory and ask the same questions. The
//! answers must be identical. Ranking is unchanged by slice 1 (same `KdTree`), so any difference is the store's.
//!
//! * real server: answers after the kill equal answers before it;
//! * control: the identical scenario on a RAM-only server (`IOTADB_EPHEMERAL=1`) must NOT reproduce them;
//! * (feature `mutants`) `IOTADB_MUTANT=vec-skip-seal` (ACK without sealing) and `IOTADB_MUTANT=vec-lossy-bits` (drop the low 16
//!   bits of every `f32` when storing) must each fail the same test.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use iotadb::http_stack::{Client, StatusCode};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(".test-data").join(format!("vec-server-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct Server {
    child: Child,
    base: String,
}

impl Server {
    async fn start(data_dir: Option<&Path>, mutant: Option<&str>) -> Server {
        let (http, resp, pg) = (free_port(), free_port(), free_port());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.env("IOTADB_ALLOW_UNAUTHENTICATED", "i-understand-every-face-is-open");
        cmd.args([http.to_string(), resp.to_string(), pg.to_string()]).stdout(Stdio::null()).stderr(Stdio::null());
        match data_dir {
            Some(d) => cmd.env("IOTADB_DATA_DIR", d).env_remove("IOTADB_EPHEMERAL"),
            None => cmd.env("IOTADB_EPHEMERAL", "1").env_remove("IOTADB_DATA_DIR"),
        };
        match mutant {
            Some(m) => cmd.env("IOTADB_MUTANT", m),
            None => cmd.env_remove("IOTADB_MUTANT"),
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
        // SIGKILL: only what was sealed before the reply survives.
        self.child.kill().unwrap();
        self.child.wait().unwrap();
    }
}

/// Points chosen so the order depends on the LOW mantissa bits: three points one and two ulps apart near 1.0 (a lossy store
/// collapses them), plus well-separated ones.
const BATCH_ONE: &str = "{\"id\":1,\"vector\":[1.0,0.0]}\n{\"id\":2,\"vector\":[1.00000012,0.0]}\n{\"id\":3,\"vector\":[1.00000024,0.0]}\n";
const BATCH_TWO: &str = "{\"id\":4,\"vector\":[5.5,5.5]}\n{\"id\":5,\"vector\":[-3.25,0.75]}\n{\"id\":6,\"vector\":[0.1,0.9]}\n";
const QUERIES: [&str; 4] = ["[1.00000024,0.0]", "[1.00000012,0.0]", "[5.0,5.0]", "[0.0,1.0]"];

async fn answers(client: &Client, base: &str) -> Vec<String> {
    let mut out = Vec::new();
    for q in QUERIES {
        for path in ["k_nearest?k=6", "nearest"] {
            let r = client.post(format!("{base}/t/{path}")).body(q.to_string()).send().await.unwrap();
            let status = r.status();
            out.push(format!("{status} {}", r.text().await.unwrap()));
        }
    }
    out
}

/// Ingest, ask, SIGKILL, restart, ask again: `(before, after)`.
async fn scenario(data_dir: Option<&Path>, mutant: Option<&str>) -> (Vec<String>, Vec<String>) {
    let client = Client::new();
    let a = Server::start(data_dir, mutant).await;
    for batch in [BATCH_ONE, BATCH_TWO] {
        let r = client.post(format!("{}/t/vector/ingest", a.base)).body(batch.to_string()).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "ingest");
    }
    let before = answers(&client, &a.base).await;
    assert!(before.iter().all(|a| a.starts_with("200")), "the writes were acknowledged, so every query must answer: {before:?}");
    a.kill();
    let b = Server::start(data_dir, mutant).await;
    let after = answers(&client, &b.base).await;
    b.kill();
    (before, after)
}

#[tokio::test]
async fn vectors_survive_sigkill_and_rank_identically() {
    let dir = scratch("durable");
    let (before, after) = scenario(Some(&dir), None).await;
    assert_eq!(after, before, "every nearest-neighbour answer after SIGKILL and restart must equal the answer before it");
}

#[tokio::test]
async fn control_a_ram_only_server_loses_the_vectors_in_the_same_scenario() {
    let (before, after) = scenario(None, None).await;
    assert_ne!(after, before, "if a RAM-only server reproduced the answers the durable test could not fail");
    assert!(after.iter().all(|a| a.starts_with("404")), "the RAM-only server must have lost the table: {after:?}");
}

#[cfg(feature = "mutants")]
#[tokio::test]
async fn mutant_acknowledging_without_sealing_fails_the_survives_test() {
    let dir = scratch("mutant-skip-seal");
    let (before, after) = scenario(Some(&dir), Some("vec-skip-seal")).await;
    assert_ne!(after, before, "vec-skip-seal acknowledges before sealing: the survives test must go red");
}

#[cfg(feature = "mutants")]
#[tokio::test]
async fn mutant_lossy_storage_fails_the_survives_test() {
    let dir = scratch("mutant-lossy");
    let (before, after) = scenario(Some(&dir), Some("vec-lossy-bits")).await;
    assert_ne!(after, before, "vec-lossy-bits drops mantissa bits, so the order of the ulp-apart points must change: the survives test must go red");
}

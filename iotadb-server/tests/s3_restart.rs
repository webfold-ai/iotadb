//! The S3 face (`/s3/*`) through the REAL server process: PUT and DELETE over HTTP, SIGKILL, start a new process on the same
//! `IOTADB_LAKE_DIR`, and read the same objects back. Before slice 0 an S3 write was committed in memory and never sealed, so a
//! restart lost every object while the banner said `durable`.
//!
//! Three runs of one scenario:
//! * the real server: the object written before the kill is there, and the object deleted before the kill is still gone;
//! * the control, a RAM-only server (no `IOTADB_LAKE_DIR`): the same scenario must LOSE the object, proving the test can fail;
//! * (feature `mutants`) the same real server with `IOTADB_MUTANT=s3-skip-seal` (ACK without sealing) and with
//!   `IOTADB_MUTANT=s3-union-refs` (the shared-directory seal, under which a deleted object returns): each must fail the test.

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
        .join(format!("s3-server-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct Server {
    child: Child,
    base: String,
}

impl Server {
    async fn start(lake_dir: Option<&Path>, mutant: Option<&str>) -> Server {
        let (http, resp, pg) = (free_port(), free_port(), free_port());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        );
        cmd.args([http.to_string(), resp.to_string(), pg.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // The row face is RAM-only here: only the lake is under test.
        cmd.env("IOTADB_EPHEMERAL", "1")
            .env_remove("IOTADB_DATA_DIR");
        match lake_dir {
            Some(d) => cmd.env("IOTADB_LAKE_DIR", d),
            None => cmd
                .env("IOTADB_ENABLE_S3", "1")
                .env_remove("IOTADB_LAKE_DIR"),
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

/// What the second process answers for the two objects: `(kept, deleted)` where `kept` is the body of `b/kept` (None if absent)
/// and `deleted` is whether `b/gone` is still readable.
struct Answers {
    kept: Option<String>,
    gone_is_readable: bool,
}

/// Writes `b/kept` and `b/gone`, deletes `b/gone`, SIGKILLs, restarts on the same directory, and reads both back.
async fn scenario(lake_dir: Option<&Path>, mutant: Option<&str>) -> Answers {
    let client = Client::new();
    let a = Server::start(lake_dir, mutant).await;
    for (key, body) in [("kept", "alpha"), ("gone", "beta")] {
        let r = client
            .put(format!("{}/s3/b/{key}", a.base))
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "PUT {key}");
    }
    let r = client
        .delete(format!("{}/s3/b/gone", a.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK, "DELETE gone");
    // Both answers are right BEFORE the kill, so any difference after it is the restart's.
    let r = client
        .get(format!("{}/s3/b/kept", a.base))
        .send()
        .await
        .unwrap();
    assert_eq!(r.text().await.unwrap(), "alpha");
    a.kill();

    let b = Server::start(lake_dir, mutant).await;
    let kept = client
        .get(format!("{}/s3/b/kept", b.base))
        .send()
        .await
        .unwrap();
    let kept = if kept.status() == StatusCode::OK {
        Some(kept.text().await.unwrap())
    } else {
        None
    };
    let gone = client
        .get(format!("{}/s3/b/gone", b.base))
        .send()
        .await
        .unwrap();
    let gone_is_readable = gone.status() == StatusCode::OK;
    b.kill();
    Answers {
        kept,
        gone_is_readable,
    }
}

fn survived(a: &Answers) -> bool {
    a.kept.as_deref() == Some("alpha") && !a.gone_is_readable
}

#[tokio::test]
async fn s3_objects_survive_sigkill_and_a_deleted_object_stays_deleted() {
    let dir = scratch("durable");
    let answers = scenario(Some(&dir), None).await;
    assert_eq!(
        answers.kept.as_deref(),
        Some("alpha"),
        "the PUT was acknowledged, so it must survive SIGKILL"
    );
    assert!(
        !answers.gone_is_readable,
        "the DELETE was acknowledged, so the object must stay gone"
    );
}

#[tokio::test]
async fn control_a_ram_only_s3_face_loses_the_objects_in_the_same_scenario() {
    let answers = scenario(None, None).await;
    assert!(
        !survived(&answers),
        "if a RAM-only server passed this scenario the durable test could not fail"
    );
    assert_eq!(
        answers.kept, None,
        "the RAM-only server must have lost the object"
    );
}

#[cfg(feature = "mutants")]
#[tokio::test]
async fn mutant_acknowledging_without_sealing_fails_the_survives_test() {
    let dir = scratch("mutant-skip-seal");
    let answers = scenario(Some(&dir), Some("s3-skip-seal")).await;
    assert!(
        !survived(&answers),
        "s3-skip-seal acknowledges before sealing: the survives test must go red"
    );
}

#[cfg(feature = "mutants")]
#[tokio::test]
async fn mutant_union_refs_seal_fails_the_delete_test() {
    let dir = scratch("mutant-union-refs");
    let answers = scenario(Some(&dir), Some("s3-union-refs")).await;
    assert_eq!(
        answers.kept.as_deref(),
        Some("alpha"),
        "the union seal still keeps what was written"
    );
    assert!(
        answers.gone_is_readable,
        "under the union seal a deleted object comes back: the delete test must go red"
    );
}

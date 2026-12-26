//! Live-process contract tests for the findings ingest route (Orca item 949 slice 2, matrix
//! rows S01/S02). The harness follows corpus_ontology.rs: the server on loopback in its
//! explicit unauthenticated mode (the same mode the other faces' contract tests run), the
//! findings route reached through the same merged router the kleis gate wraps.

use iotadb::http_stack::{Client, StatusCode};
use serde_json::{json, Value};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../.test-data")
        .join(format!("findings-ingest-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct Server {
    child: Child,
    base: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

async fn start_at(root: &Path) -> Server {
    let ports = [port(), port(), port()];
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
    cmd.args(ports.map(|p| p.to_string()))
        .env_clear()
        .env("IOTADB_DATA_DIR", root)
        .env("IOTADB_LAKE_DIR", root.join("lake"))
        .env("IOTADB_CLUSTER_PEERS", "")
        .env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        )
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut child = cmd.spawn().unwrap();
    let base = format!("http://127.0.0.1:{}", ports[0]);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(child.try_wait().unwrap().is_none(), "server exited");
        if Client::new()
            .get(format!("{base}/readyz"))
            .send()
            .await
            .is_ok()
        {
            break;
        }
        assert!(Instant::now() < deadline, "server startup deadline");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    Server { child, base }
}

async fn send(base: &str, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mut req = match method {
            "POST" => Client::new().post(format!("{base}{path}")),
            _ => Client::new().get(format!("{base}{path}")),
        };
        if let Some(body) = body.clone() {
            req = req
                .header(
                    "content-type",
                    iotadb::http_stack::header_value("application/json"),
                )
                .body(body.to_string());
        }
        let r = req.send().await.unwrap();
        let status = r.status();
        let v: Value = serde_json::from_slice(&r.bytes().await).unwrap();
        if status == StatusCode::SERVICE_UNAVAILABLE
            && ["warming", "busy"].contains(&v["status"].as_str().unwrap_or(""))
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        return (status, v);
    }
}

/// One SARIF log carrying one result with a fixed partial fingerprint.
fn sarif_payload(scope: &str, source: &str, repository: &str, fingerprint: &str) -> Value {
    json!({
        "scope": scope,
        "source": source,
        "repository": repository,
        "payload": {
            "version": "2.1.0",
            "runs": [{
                "tool": {"driver": {
                    "name": "talon-scan",
                    "rules": [{"id": "SS-WEB-HDR-001", "shortDescription": {"text": "Security header missing"}}]
                }},
                "results": [{
                    "ruleId": "SS-WEB-HDR-001",
                    "level": "warning",
                    "message": {"text": "x-frame-options header is missing"},
                    "locations": [{"physicalLocation": {"artifactLocation": {"uri": "https://acme.test/"}}}],
                    "partialFingerprints": {"talonWebV1": fingerprint}
                }]
            }]
        }
    })
}

#[tokio::test]
async fn a_finding_ingested_twice_deduplicates_by_fingerprint() {
    let server = start_at(&scratch("dedup")).await;
    let payload = sarif_payload("acme", "talon-scan", "acme/widgets", "abcd1234abcd1234");

    let (status, first) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["created"], 1, "{first}");
    assert_eq!(first["updated"], 0);
    assert_eq!(first["received"], 1);

    // The same payload again: the fingerprint is the identity, so the record updates in
    // place instead of landing a second finding.
    let (_, second) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(payload.clone()),
    )
    .await;
    assert_eq!(second["created"], 0, "{second}");
    assert_eq!(second["updated"], 1);

    // A different fingerprint in the same scope is a separate record.
    let other = sarif_payload("acme", "talon-scan", "acme/widgets", "eeee5678eeee5678");
    let (_, third) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(other),
    )
    .await;
    assert_eq!(third["created"], 1, "{third}");

    // The same fingerprint in another scope lands separately.
    let scoped = sarif_payload("other", "talon-scan", "acme/widgets", "abcd1234abcd1234");
    let (_, fourth) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(scoped),
    )
    .await;
    assert_eq!(fourth["created"], 1, "{fourth}");

    // The list face reflects the dedup: two in acme (both ingests of one fingerprint count
    // once), one in other; the acme page carries the episode provenance.
    let (_, list) = send(
        &server.base,
        "GET",
        "/ontology/v1/findings?scope=acme",
        None,
    )
    .await;
    assert_eq!(list["total"], 2, "{list}");
    let items = list["items"].as_array().unwrap();
    let head = &items[0];
    assert_eq!(head["properties"]["severity"], "medium");
    assert_eq!(head["properties"]["triage_status"], "new");
    assert_eq!(head["properties"]["repository"], "acme/widgets");
    let provenance = head["provenance"].as_array().unwrap();
    assert_eq!(provenance.len(), 1, "{head}");
    assert_eq!(provenance[0]["verified"], false);
    assert!(
        provenance[0]["episode_id"]
            .as_str()
            .unwrap()
            .starts_with("ep:acme:"),
        "{head}"
    );

    // A severity filter narrows the page.
    let (_, high) = send(
        &server.base,
        "GET",
        "/ontology/v1/findings?scope=acme&severity=high",
        None,
    )
    .await;
    assert_eq!(high["total"], 0, "{high}");
}

#[tokio::test]
async fn scan_jsonl_and_manual_records_ingest_through_the_same_route() {
    let server = start_at(&scratch("shapes")).await;

    let jsonl = json!({
        "scope": "acme",
        "source": "talon-scan",
        "payload": "{\"rule\":\"ssh-private-key-exfil\",\"severity\":\"critical\",\"title\":\"Private key committed\",\"file\":\"deploy/id_rsa\",\"evidence\":\"BEGIN OPENSSH PRIVATE KEY\"}\n{\"rule\":\"reverse-shell\",\"severity\":\"critical\",\"title\":\"Reverse shell pattern\",\"file\":\"tools/shell.sh\",\"evidence\":\"nc -e /bin/sh\"}\n",
    });
    let (status, first) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(jsonl),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["created"], 2, "{first}");

    // A manual record rides the same route: a single object payload, envelope labels fill
    // the record's repository and source.
    let manual = json!({
        "scope": "acme",
        "source": "pentest-desk",
        "repository": "acme/widgets",
        "payload": {
            "fingerprint": "manual-sqli-1",
            "title": "SQL injection in search",
            "severity": "critical",
            "category": "sqli-union",
            "description": "Union-based injection in the search parameter",
            "poc_steps": ["fetch /search?q='", "observe the SQL error"],
            "cvss_vector": "CVSS:3.1/AV:N/AC:L/PR:N/UI:N/S:U/C:H/I:H/A:H",
            "cvss_score": 9.8,
            "triage_status": "new"
        }
    });
    let (_, second) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(manual),
    )
    .await;
    assert_eq!(second["created"], 1, "{second}");

    let (_, list) = send(
        &server.base,
        "GET",
        "/ontology/v1/findings?scope=acme&severity=critical",
        None,
    )
    .await;
    assert_eq!(list["total"], 3, "{list}");
    let manual_item = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["properties"]["fingerprint"] == "manual-sqli-1")
        .expect("the manual record is listed")
        .clone();
    assert_eq!(manual_item["properties"]["source"], "pentest-desk");
    assert_eq!(manual_item["properties"]["cvss_score"], 9.8);
    assert_eq!(
        manual_item["properties"]["poc_steps"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // A record outside the severity vocabulary is refused by name.
    let bad = json!({"scope": "acme", "payload": {"fingerprint": "fp-x", "severity": "moderate"}});
    let (status, err) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(bad),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
    assert!(err["error"].as_str().unwrap().contains("severity"), "{err}");

    // An invalid scope is refused before anything lands.
    let bad_scope =
        json!({"scope": "../escape", "payload": {"fingerprint": "fp-y", "severity": "high"}});
    let (status, err) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(bad_scope),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
}

#[tokio::test]
async fn ingested_findings_replay_after_a_restart() {
    let root = scratch("replay");
    {
        let server = start_at(&root).await;
        let payload = sarif_payload("acme", "talon-scan", "acme/widgets", "abcd1234abcd1234");
        let (status, first) = send(
            &server.base,
            "POST",
            "/ontology/v1/findings/ingest",
            Some(payload.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["created"], 1, "{first}");
        // The server drops here: killed, waited, its sealed store left on disk.
    }

    let server = start_at(&root).await;
    // The record survived the seal/reload: the same payload re-ingested updates, never
    // creates, and the provenance triple is intact on the rehydrated store.
    let payload = sarif_payload("acme", "talon-scan", "acme/widgets", "abcd1234abcd1234");
    let (_, second) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(payload),
    )
    .await;
    assert_eq!(second["created"], 0, "{second}");
    assert_eq!(second["updated"], 1);

    let (_, list) = send(
        &server.base,
        "GET",
        "/ontology/v1/findings?scope=acme",
        None,
    )
    .await;
    assert_eq!(list["total"], 1, "{list}");
    let item = &list["items"].as_array().unwrap()[0];
    let provenance = item["provenance"].as_array().unwrap();
    assert!(!provenance.is_empty(), "{item}");
    assert_eq!(item["properties"]["fingerprint"], "abcd1234abcd1234");
}

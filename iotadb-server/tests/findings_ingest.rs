//! Live-process contract tests for the findings ingest route (Orca item 949 slice 2, matrix
//! rows S01/S02). The harness follows corpus_ontology.rs: the server on loopback in its
//! explicit unauthenticated mode (the same mode the other faces' contract tests run), the
//! findings route reached through the same merged router the kleis gate wraps.

#![recursion_limit = "256"]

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

#[tokio::test]
async fn sarif_records_obey_the_record_bounds_at_the_route() {
    let server = start_at(&scratch("sarif-bounds")).await;
    let mut over = sarif_payload("acme", "talon-scan", "acme/widgets", "abcd1234abcd1234");
    over["payload"]["runs"][0]["results"][0]["message"]["text"] = json!("x".repeat(8193));
    let (status, err) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(over),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");

    // The same record at the boundary is accepted: the bound is the record's, not an
    // off-by-one.
    let mut at = sarif_payload("acme", "talon-scan", "acme/widgets", "abcd1234abcd1234");
    at["payload"]["runs"][0]["results"][0]["message"]["text"] = json!("x".repeat(8192));
    let (status, ok) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(at),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{ok}");
    assert_eq!(ok["created"], 1, "{ok}");

    // A supplied fingerprint over the record bound is refused too.
    let mut long_fp = sarif_payload("acme", "talon-scan", "acme/widgets", "");
    long_fp["payload"]["runs"][0]["results"][0]["partialFingerprints"] =
        json!({"talonWebV1": "f".repeat(257)});
    let (status, err) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(long_fp),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");

    // A rule title over its bound is refused.
    let mut long_title = sarif_payload("acme", "talon-scan", "acme/widgets", "abcd1234abcd1234");
    long_title["payload"]["runs"][0]["tool"]["driver"]["rules"][0]["shortDescription"]["text"] =
        json!("t".repeat(513));
    let (status, err) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(long_title),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
}

/// An upstream-shaped record carrying every one of the 48 columns with synthetic values.
fn upstream_shaped_record() -> Value {
    json!({
        "id": "row-synthetic-1",
        "scanId": "scan-synthetic-9",
        "templateId": "tmpl-synthetic-7",
        "title": "synthetic",
        "description": "synthetic",
        "severity": "high",
        "category": "synthetic-cat",
        "status": "discovered",
        "fingerprint": "fp-census-route",
        "triageStatus": "accepted",
        "triageNote": "synthetic",
        "triagedAt": "2026-01-01T00:00:00Z",
        "triageExpiresAt": "2026-02-01T00:00:00Z",
        "triageApprover": "synthetic",
        "scope": "in-scope",
        "scopeReason": "synthetic",
        "scopeSource": "synthetic",
        "businessContext": {"synthetic": true},
        "workflowStatus": "todo",
        "workflowAssignee": "synthetic",
        "workflowUpdatedAt": "2026-01-02T00:00:00Z",
        "score": 80,
        "confidence": 0.9,
        "cvssVector": "CVSS:3.1/synthetic",
        "cvssScore": 7.5,
        "evidenceRequest": "synthetic",
        "evidenceResponse": "synthetic",
        "evidenceAnalysis": "synthetic",
        "layerVerdicts": [{"verdict": "synthetic"}],
        "impactAssessment": {"blast": "synthetic"},
        "pocSteps": ["synthetic step", {"id": "s1", "kind": "setup"}],
        "verificationSpec": {"synthetic": true},
        "semanticDedupe": {"anchor": "synthetic"},
        "findingRank": 3,
        "pocExecution": {"outcome": "synthetic"},
        "verificationResult": {"status": "synthetic"},
        "sourceVerification": {"synthetic": true},
        "reviewAnnotation": {"path": "synthetic.rs"},
        "modelVerification": {"verdict": "synthetic"},
        "liveVerification": {"live": "synthetic"},
        "reproduction": {"recipe": "synthetic"},
        "executedPoc": {"outcome": "script-matched"},
        "rootCause": {"bugClass": "synthetic"},
        "variantOf": ["fp-other-synthetic"],
        "tool": "synthetic-tool",
        "repo": "synthetic/repo",
        "source": "synthetic-ci",
        "timestamp": 1767139200000i64
    })
}

#[tokio::test]
async fn an_upstream_shaped_record_lands_all_48_columns_and_keeps_its_source() {
    let server = start_at(&scratch("columns")).await;
    let envelope = json!({
        "scope": "fixture",
        "source": "envelope",
        "repository": "synthetic/repo",
        "payload": upstream_shaped_record()
    });
    let (status, first) = send(
        &server.base,
        "POST",
        "/ontology/v1/findings/ingest",
        Some(envelope),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["created"], 1, "{first}");

    // The record's own scope annotation survives beside the envelope namespace: the route
    // writes the envelope scope nowhere on the entity.
    let (_, list) = send(
        &server.base,
        "GET",
        "/ontology/v1/findings?scope=fixture&episodes=full",
        None,
    )
    .await;
    assert_eq!(list["total"], 1, "{list}");
    let item = &list["items"].as_array().unwrap()[0];
    let props = &item["properties"];
    let columns = [
        "id",
        "scan_id",
        "template_id",
        "title",
        "description",
        "severity",
        "category",
        "status",
        "fingerprint",
        "triage_status",
        "triage_note",
        "triaged_at",
        "triage_expires_at",
        "triage_approver",
        "scope",
        "scope_reason",
        "scope_source",
        "business_context",
        "workflow_status",
        "workflow_assignee",
        "workflow_updated_at",
        "score",
        "confidence",
        "cvss_vector",
        "cvss_score",
        "evidence_request",
        "evidence_response",
        "evidence_analysis",
        "layer_verdicts",
        "impact_assessment",
        "poc_steps",
        "verification_spec",
        "semantic_dedupe",
        "rank",
        "poc_execution",
        "verification_result",
        "source_verification",
        "review_annotation",
        "model_verification",
        "live_verification",
        "reproduction",
        "executed_poc",
        "root_cause",
        "variants",
        "tool",
        "repository",
        "source",
        "timestamp",
    ];
    for column in columns {
        assert!(
            props.as_object().unwrap().contains_key(column),
            "property {column} missing from the read face"
        );
    }
    assert_eq!(props["scope"], "in-scope");
    assert_eq!(props["scan_id"], "scan-synthetic-9");
    assert_eq!(props["repository"], "synthetic/repo");
    assert_eq!(props["timestamp"].as_f64(), Some(1767139200000.0));
    assert_eq!(props["poc_steps"].as_array().unwrap().len(), 2);
    assert_eq!(props["poc_steps"][1]["kind"], "setup");

    // The episode retains the complete source record: the upstream camelCase column names
    // are still there, untouched by normalisation.
    let provenance = item["provenance"].as_array().unwrap();
    assert_eq!(provenance.len(), 1, "{item}");
    let content: Value = serde_json::from_str(provenance[0]["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["scanId"], "scan-synthetic-9");
    assert_eq!(content["rootCause"]["bugClass"], "synthetic");
    assert_eq!(content["scope"], "in-scope");
}

#[tokio::test]
async fn poc_steps_and_variants_keep_their_presence_state_at_the_route() {
    let server = start_at(&scratch("presence")).await;
    let cases = [
        (
            "absent",
            json!({"severity": "low", "fingerprint": "p-absent"}),
        ),
        (
            "null",
            json!({"severity": "low", "fingerprint": "p-null", "poc_steps": Value::Null}),
        ),
        (
            "empty",
            json!({"severity": "low", "fingerprint": "p-empty", "poc_steps": []}),
        ),
        (
            "structured",
            json!({"severity": "low", "fingerprint": "p-structured", "poc_steps": [{"kind": "setup"}]}),
        ),
    ];
    for (tag, record) in cases {
        let (status, v) = send(
            &server.base,
            "POST",
            "/ontology/v1/findings/ingest",
            Some(json!({"scope": "fixture", "payload": record})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{tag}: {v}");
    }
    let (_, list) = send(
        &server.base,
        "GET",
        "/ontology/v1/findings?scope=fixture",
        None,
    )
    .await;
    let items = list["items"].as_array().unwrap();
    let read = |fp: &str| -> Value {
        items
            .iter()
            .find(|i| i["properties"]["fingerprint"] == fp)
            .unwrap()["properties"]["poc_steps"]
            .clone()
    };
    assert!(read("p-absent").is_null());
    assert!(read("p-null").is_null());
    assert_eq!(read("p-empty").as_array().unwrap().len(), 0);
    assert_eq!(read("p-structured").as_array().unwrap()[0]["kind"], "setup");
}

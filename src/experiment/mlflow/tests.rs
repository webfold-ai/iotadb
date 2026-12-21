//! The tracking face's tests: the round trip through the record, the refusals, and the fixture pairs.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use servelet_core::Method;

use super::protocol::*;
use super::*;
use crate::experiment::schema::Record;
use crate::http_stack::Request;

fn scratch(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join(".test-data")
        .join(format!("mlflow-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn service(tag: &str) -> MlflowService {
    MlflowService::open(&scratch(tag)).expect("the record opens")
}

fn create(service: &mut MlflowService, name: &str) -> String {
    service
        .create_experiment(CreateExperimentRequest {
            name: name.to_string(),
            artifact_location: None,
            tags: Vec::new(),
        })
        .unwrap()
        .experiment_id
}

fn open_run(service: &mut MlflowService, experiment_id: &str, name: &str, start_ms: i64) -> String {
    service
        .create_run(CreateRunRequest {
            experiment_id: experiment_id.to_string(),
            user_id: "ann".to_string(),
            start_time: Some(start_ms),
            tags: vec![
                RunTag {
                    key: "model".to_string(),
                    value: "ridge".to_string(),
                },
                RunTag {
                    key: "dataset".to_string(),
                    value: "sha256:deadbeef".to_string(),
                },
                RunTag {
                    key: "mlflow.source.name".to_string(),
                    value: "train.py".to_string(),
                },
            ],
            run_name: Some(name.to_string()),
        })
        .unwrap()
        .run
        .info
        .run_id
}

#[test]
fn the_tracking_round_trip_lands_as_a_queryable_record() {
    let mut s = service("roundtrip");
    let experiment_id = create(&mut s, "tiny");
    let run_id = open_run(&mut s, &experiment_id, "run-1", 1_700_000_000_000);

    s.log_param(LogParamRequest {
        run_id: run_id.clone(),
        key: "lr".to_string(),
        value: "0.1".to_string(),
    })
    .unwrap();
    s.log_metric(LogMetricRequest {
        run_id: run_id.clone(),
        key: "loss".to_string(),
        value: 0.9,
        timestamp: 1_700_000_001_000,
        step: 0,
    })
    .unwrap();
    s.log_metric(LogMetricRequest {
        run_id: run_id.clone(),
        key: "loss".to_string(),
        value: 0.5,
        timestamp: 1_700_000_002_000,
        step: 1,
    })
    .unwrap();
    s.set_tag(SetTagRequest {
        run_id: run_id.clone(),
        key: "stage".to_string(),
        value: "dev".to_string(),
    })
    .unwrap();
    let artifact = s
        .log_artifact(&run_id, "model/weights.bin", b"\x00\x01")
        .unwrap();
    assert_eq!(artifact.bytes, 2);
    let updated = s
        .update_run(UpdateRunRequest {
            run_id: run_id.clone(),
            status: Some(status::FINISHED.to_string()),
            end_time: Some(1_700_000_003_000),
            run_name: None,
        })
        .unwrap();
    assert_eq!(updated.run_info.status, status::FINISHED);

    let view = s.run_view(&run_id).expect("the run is readable");
    assert_eq!(view.info.run_name, "run-1");
    assert_eq!(view.info.status, status::FINISHED);
    assert_eq!(view.info.end_time, 1_700_000_003_000);
    assert_eq!(
        view.data.params,
        vec![Param {
            key: "lr".to_string(),
            value: "0.1".to_string()
        }]
    );
    assert_eq!(
        view.data
            .metrics
            .iter()
            .find(|m| m.key == "loss")
            .unwrap()
            .value,
        0.5
    );
    assert!(view
        .data
        .tags
        .iter()
        .any(|t| t.key == "stage" && t.value == "dev"));

    let history = s.metric_history(&run_id, "loss");
    assert_eq!(
        history.iter().map(|m| m.step).collect::<Vec<_>>(),
        vec![0, 1],
        "step order is the history order"
    );
    assert_eq!(s.artifacts(&run_id, "").files.len(), 1);

    // already_ran: the fingerprint recomputed from the annotations finds the run.
    let fingerprint = s
        .fingerprint_of(&run_id)
        .expect("the run has a fingerprint");
    assert_eq!(s.already_ran(&fingerprint), vec![run_id.clone()]);

    let page = s
        .search_runs(SearchRunsRequest {
            experiment_ids: vec![experiment_id.clone()],
            filter: Some("params.lr = '0.1'".to_string()),
            max_results: Some(1),
            ..SearchRunsRequest::default()
        })
        .unwrap();
    assert_eq!(page.runs.len(), 1);
    assert_eq!(page.runs[0].info.run_id, run_id);
    assert_eq!(page.next_page_token, None);
}

#[test]
fn a_parameter_cannot_change_but_a_tag_can() {
    let mut s = service("param");
    let experiment_id = create(&mut s, "tiny");
    let run_id = open_run(&mut s, &experiment_id, "run-1", 1_700_000_000_000);
    s.log_param(LogParamRequest {
        run_id: run_id.clone(),
        key: "lr".to_string(),
        value: "0.1".to_string(),
    })
    .unwrap();
    let err = s
        .log_param(LogParamRequest {
            run_id: run_id.clone(),
            key: "lr".to_string(),
            value: "0.2".to_string(),
        })
        .unwrap_err();
    assert_eq!(err.code, error_code::INVALID_PARAMETER_VALUE);
    // The same value again is allowed (and is a no-op event), and a tag is last-wins.
    s.log_param(LogParamRequest {
        run_id: run_id.clone(),
        key: "lr".to_string(),
        value: "0.1".to_string(),
    })
    .unwrap();
    s.set_tag(SetTagRequest {
        run_id: run_id.clone(),
        key: "stage".to_string(),
        value: "a".to_string(),
    })
    .unwrap();
    s.set_tag(SetTagRequest {
        run_id: run_id.clone(),
        key: "stage".to_string(),
        value: "b".to_string(),
    })
    .unwrap();
    let view = s.run_view(&run_id).unwrap();
    assert_eq!(
        view.data
            .tags
            .iter()
            .find(|t| t.key == "stage")
            .unwrap()
            .value,
        "b"
    );
}

#[test]
fn an_unknown_run_is_resource_does_not_exist() {
    let mut s = service("unknown");
    let err = s
        .log_metric(LogMetricRequest {
            run_id: "nope".to_string(),
            key: "loss".to_string(),
            value: 1.0,
            timestamp: 0,
            step: 0,
        })
        .unwrap_err();
    assert_eq!(err.status, 404);
    assert_eq!(err.code, error_code::RESOURCE_DOES_NOT_EXIST);
}

#[test]
fn a_nested_run_is_an_attempt_of_its_parent() {
    let mut s = service("nested");
    let experiment_id = create(&mut s, "tiny");
    let parent = open_run(&mut s, &experiment_id, "parent", 1_700_000_000_000);
    let child = s
        .create_run(CreateRunRequest {
            experiment_id: experiment_id.clone(),
            user_id: "ann".to_string(),
            start_time: Some(1_700_000_001_000),
            tags: vec![RunTag {
                key: "mlflow.parentRunId".to_string(),
                value: parent.clone(),
            }],
            run_name: Some("trial-0".to_string()),
        })
        .unwrap();
    assert_eq!(child.run.info.run_id.len(), 32);
    let records = s.writer.records_with_rev().unwrap();
    let attempts = records
        .iter()
        .filter(|(_, r)| matches!(r, Record::Attempt(_)))
        .count();
    assert_eq!(
        attempts, 1,
        "the nested run wrote one attempt on the parent"
    );
}

#[test]
fn a_multipart_body_yields_its_fields_and_file() {
    let body = b"--BOUND\r\nContent-Disposition: form-data; name=\"run_id\"\r\n\r\nabc\r\n--BOUND\r\nContent-Disposition: form-data; name=\"file\"; filename=\"m.json\"\r\nContent-Type: application/json\r\n\r\n{\"a\":1}\r\n--BOUND--\r\n";
    let parts = parse_multipart("multipart/form-data; boundary=BOUND", body).unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].name, "run_id");
    assert_eq!(parts[0].data, b"abc");
    assert_eq!(parts[1].filename.as_deref(), Some("m.json"));
    assert_eq!(parts[1].data, b"{\"a\":1}");
    assert!(parse_multipart("application/json", body).is_err());
}

/// The fixture pairs: one request/response pair per route, replayed against one fresh server.
///
/// `UPDATE_FIXTURES=1` rewrites each `response` from what the server actually answered (the
/// catalog's `dump_fixtures` pattern), so a fixture is a real answer, not a hand-written guess.
#[tokio::test]
async fn the_tracking_fixture_pairs_replay() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mlflow/tracking.json");
    let update = std::env::var("UPDATE_FIXTURES").is_ok();
    let mut doc: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).expect("the fixture file"))
            .expect("valid JSON");
    let service = MlflowService::open(&scratch("fixtures")).unwrap();
    let router = mlflow_router(MlflowState::new(service, MlflowAuth::AllowAll));
    let cases = doc["cases"].as_array().cloned().unwrap_or_default();
    let mut replayed = Vec::new();
    let mut run_id = String::new();
    let mut experiment_id = String::new();
    for mut case in cases {
        let substitute = |text: &str| {
            text.replace("{run_id}", &run_id)
                .replace("{experiment_id}", &experiment_id)
        };
        let method = match case["method"].as_str().unwrap_or("GET") {
            "POST" => Method::POST,
            "GET" => Method::GET,
            other => panic!("unsupported fixture method {other}"),
        };
        let uri =
            servelet_core::parse_uri(&substitute(case["path"].as_str().unwrap())).expect("a URI");
        let mut request = Request::new(method, uri);
        if let Some(body) = case.get("request").filter(|b| !b.is_null()) {
            request = request.with_body(
                serde_json::to_vec(&substitute_value(body.clone(), &substitute)).unwrap(),
            );
        }
        if let Some(multipart) = case.get("request_multipart").filter(|m| !m.is_null()) {
            let boundary = "----iotadbFixture";
            let mut body = Vec::new();
            for (name, value) in multipart["fields"].as_object().cloned().unwrap_or_default() {
                body.extend_from_slice(
                    format!(
                        "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n"
                    )
                    .as_bytes(),
                );
                body.extend_from_slice(value.as_str().unwrap_or("").as_bytes());
                body.extend_from_slice(b"\r\n");
            }
            let filename = multipart["filename"].as_str().unwrap_or("artifact");
            let content = multipart["content"].as_str().unwrap_or("");
            body.extend_from_slice(
                format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/octet-stream\r\n\r\n").as_bytes(),
            );
            body.extend_from_slice(content.as_bytes());
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
            let content_type = format!("multipart/form-data; boundary={boundary}");
            request = request
                .with_header(
                    "content-type",
                    crate::http_stack::header_value(content_type.as_str()),
                )
                .with_body(body);
        }
        let response = router.handle(request).await;
        let status = response.status().as_u16();
        let body: Value = serde_json::from_slice(&response.stream_body()).unwrap_or(Value::Null);
        if let Some(id) = body.pointer("/run/info/run_id").and_then(Value::as_str) {
            run_id = id.to_string();
        }
        if let Some(id) = body.pointer("/experiment_id").and_then(Value::as_str) {
            experiment_id = id.to_string();
        }
        let route = case["route"].as_str().unwrap_or("?").to_string();
        if update {
            case["response"]["status"] = json!(status);
            case["response"]["body"] = body;
        } else {
            assert_eq!(
                status,
                case["response"]["status"].as_u64().unwrap() as u16,
                "{route}: status"
            );
            let volatile: Vec<String> = case["response"]["volatile"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .iter()
                .filter_map(|p| p.as_str().map(str::to_string))
                .collect();
            let mut actual = body;
            let mut expected = case["response"]["body"].clone();
            for pointer in &volatile {
                blank(&mut actual, pointer);
                blank(&mut expected, pointer);
            }
            assert_eq!(actual, expected, "{route}: body");
        }
        replayed.push(case);
    }
    assert_eq!(
        replayed
            .iter()
            .map(|c| c["route"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        [
            "experiments.create",
            "experiments.get-by-name",
            "runs.create",
            "runs.log-parameter",
            "runs.log-metric",
            "runs.log-batch",
            "runs.set-tag",
            "runs.update-info",
            "runs.log-artifact",
            "runs.get",
            "runs.search",
            "metrics.get-history",
            "artifacts.list",
        ]
        .to_vec(),
        "every route has a pair, in replay order"
    );
    if update {
        doc["cases"] = Value::Array(replayed);
        std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap() + "\n").unwrap();
    }
}

/// Replace `{run_id}`/`{experiment_id}` in every string of a JSON value.
fn substitute_value(value: Value, substitute: &impl Fn(&str) -> String) -> Value {
    match value {
        Value::String(s) => Value::String(substitute(&s)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| substitute_value(v, substitute))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(k, v)| (k, substitute_value(v, substitute)))
                .collect(),
        ),
        other => other,
    }
}

/// Replace a volatile field with a type marker, so presence and type are still compared.
fn blank(value: &mut Value, pointer: &str) {
    let parts: Vec<&str> = pointer.split('/').filter(|p| !p.is_empty()).collect();
    let Some((last, parents)) = parts.split_last() else {
        return;
    };
    let mut cursor = value;
    for part in parents {
        cursor = match cursor {
            Value::Array(items) => match items.get_mut(part.parse::<usize>().unwrap_or(0)) {
                Some(v) => v,
                None => return,
            },
            Value::Object(map) => match map.get_mut(*part) {
                Some(v) => v,
                None => return,
            },
            _ => return,
        };
    }
    if let Value::Object(map) = cursor {
        if let Some(slot) = map.get_mut(*last) {
            let replacement = match &*slot {
                Value::String(_) => json!("<volatile:string>"),
                Value::Number(_) => json!(0),
                other => other.clone(),
            };
            *slot = replacement;
        }
    }
}

// ── the fixes the independent review gated on ─────────────────────────────

use crate::experiment::adapters::mlflow::MlflowAdapter;
use crate::experiment::source::{SourceAdapter, SourceFormat};
use crate::experiment::writer::ExperimentRecordWriter;

/// A minimal `mlruns/` tree: one experiment, one run whose model is a PARAM and whose dataset is
/// a TAG (the shape the review measured the two faces disagreeing on).
fn write_mlruns(root: &Path) {
    let experiment = root.join("0");
    let run = experiment.join("0123456789abcdef0123456789abcdef");
    std::fs::create_dir_all(run.join("params")).unwrap();
    std::fs::create_dir_all(run.join("tags")).unwrap();
    std::fs::write(
        experiment.join("meta.yaml"),
        "artifact_location: file:///mlruns/0\nexperiment_id: '0'\nlifecycle_stage: active\nname: tiny\n",
    )
    .unwrap();
    std::fs::write(
        run.join("meta.yaml"),
        "artifact_uri: file:///mlruns/0/0123456789abcdef0123456789abcdef/artifacts\nend_time: 1700000005000\nexperiment_id: '0'\nlifecycle_stage: active\nrun_id: 0123456789abcdef0123456789abcdef\nrun_name: run-1\nsource_name: train.py\nstart_time: 1700000000000\nstatus: 3\ntags:\n- key: mlflow.source.name\n  value: train.py\n",
    )
    .unwrap();
    std::fs::write(run.join("params/lr"), "0.1\n").unwrap();
    std::fs::write(run.join("params/epochs"), "3\n").unwrap();
    std::fs::write(run.join("params/model"), "ridge\n").unwrap();
    std::fs::write(run.join("tags/dataset"), "sha256:deadbeef\n").unwrap();
}

/// G2: the same logical run through either face yields the identical key.
#[test]
fn the_http_face_and_the_file_store_derive_one_identity() {
    let dir = scratch("identity");
    let mlruns = dir.join("mlruns");
    write_mlruns(&mlruns);

    let absorbed = MlflowAdapter.absorb(&mlruns).unwrap();
    assert_eq!(absorbed.len(), 1);
    let file_store_key = absorbed[0].run.fingerprint.clone();
    assert_eq!(
        absorbed[0].run.model, "ridge",
        "the model parameter is the model"
    );

    {
        let mut writer = ExperimentRecordWriter::open(&dir).unwrap();
        writer.absorb(SourceFormat::Mlflow, &mlruns).unwrap();
        writer.seal().unwrap();
    }

    let mut s = MlflowService::open(&dir).unwrap();
    let experiment_id = create(&mut s, "tiny");
    let run_id = s
        .create_run(CreateRunRequest {
            experiment_id,
            user_id: "ann".to_string(),
            start_time: Some(1_700_000_000_000),
            tags: vec![
                RunTag {
                    key: "mlflow.source.name".to_string(),
                    value: "train.py".to_string(),
                },
                RunTag {
                    key: "dataset".to_string(),
                    value: "sha256:deadbeef".to_string(),
                },
            ],
            run_name: Some("run-1".to_string()),
        })
        .unwrap()
        .run
        .info
        .run_id;
    for (key, value) in [("lr", "0.1"), ("epochs", "3"), ("model", "ridge")] {
        s.log_param(LogParamRequest {
            run_id: run_id.clone(),
            key: key.to_string(),
            value: value.to_string(),
        })
        .unwrap();
    }
    assert_eq!(
        s.fingerprint_of(&run_id).unwrap().key(),
        file_store_key,
        "the same logical run has one identity through either face"
    );
}

/// One request per route, with everything filled in so the handler would answer 200.
fn route_cases(run_id: &str, experiment_id: &str) -> Vec<(&'static str, Request)> {
    let uri = |path: &str| servelet_core::parse_uri(path).expect("a URI");
    let get = |path: &str| Request::new(Method::GET, uri(path));
    let post = |path: &str, body: Value| {
        Request::new(Method::POST, uri(path)).with_body(serde_json::to_vec(&body).unwrap())
    };
    let base = API_BASE;
    let boundary = "----iotadbAuthTest";
    let multipart = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"run_id\"\r\n\r\n{run_id}\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"artifact_path\"\r\n\r\nmodel\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"m.json\"\r\nContent-Type: application/json\r\n\r\n{{\"a\":1}}\r\n--{boundary}--\r\n"
    );
    vec![
        (
            "experiments.create",
            post(
                &format!("{base}/experiments/create"),
                json!({"name": "another"}),
            ),
        ),
        (
            "experiments.get-by-name",
            get(&format!(
                "{base}/experiments/get-by-name?experiment_name=tiny"
            )),
        ),
        (
            "runs.create",
            post(
                &format!("{base}/runs/create"),
                json!({"experiment_id": experiment_id, "user_id": "ann", "tags": []}),
            ),
        ),
        (
            "runs.log-metric",
            post(
                &format!("{base}/runs/log-metric"),
                json!({"run_id": run_id, "key": "loss", "value": 1.0, "timestamp": 1, "step": 0}),
            ),
        ),
        (
            "runs.log-parameter",
            post(
                &format!("{base}/runs/log-parameter"),
                json!({"run_id": run_id, "key": "alpha", "value": "1"}),
            ),
        ),
        (
            "runs.log-batch",
            post(
                &format!("{base}/runs/log-batch"),
                json!({"run_id": run_id, "metrics": [], "params": [], "tags": [{"key": "batch", "value": "1"}]}),
            ),
        ),
        (
            "runs.set-tag",
            post(
                &format!("{base}/runs/set-tag"),
                json!({"run_id": run_id, "key": "stage", "value": "dev"}),
            ),
        ),
        (
            "runs.update",
            post(
                &format!("{base}/runs/update"),
                json!({"run_id": run_id, "status": "RUNNING"}),
            ),
        ),
        (
            "runs.update-info",
            post(
                &format!("{base}/runs/update-info"),
                json!({"run_id": run_id, "end_time": 1_700_000_003_000i64}),
            ),
        ),
        (
            "runs.log-artifact",
            Request::new(Method::POST, uri(&format!("{base}/runs/log-artifact")))
                .with_header(
                    "content-type",
                    crate::http_stack::header_value(format!(
                        "multipart/form-data; boundary={boundary}"
                    )),
                )
                .with_body(multipart.into_bytes()),
        ),
        ("runs.get", get(&format!("{base}/runs/get?run_id={run_id}"))),
        (
            "runs.search",
            post(
                &format!("{base}/runs/search"),
                json!({"experiment_ids": []}),
            ),
        ),
        (
            "metrics.get-history",
            get(&format!(
                "{base}/metrics/get-history?run_id={run_id}&metric_key=loss"
            )),
        ),
        (
            "artifacts.list",
            get(&format!("{base}/artifacts/list?run_id={run_id}&path=")),
        ),
    ]
}

/// G3: every route answers 401 without a credential and 200 with one that holds the grants.
#[tokio::test]
async fn every_route_is_guarded_by_the_auth_middleware() {
    let dir = scratch("auth");
    let mut service = MlflowService::open(&dir).unwrap();
    let experiment_id = create(&mut service, "tiny");
    let run_id = open_run(&mut service, &experiment_id, "run-1", 1_700_000_000_000);
    let auth = MlflowAuth::ephemeral_edge("wh");
    for (object, relation) in [
        ("mlflow".to_string(), "read"),
        ("mlflow".to_string(), "write"),
        ("experiment:tiny".to_string(), "read"),
        (format!("run:{run_id}"), "read"),
        (format!("run:{run_id}"), "write"),
    ] {
        auth.grant(&object, relation, "user:root").unwrap();
    }
    let router = mlflow_router(MlflowState::new(service, auth));

    let cases = route_cases(&run_id, &experiment_id);
    assert_eq!(cases.len(), 14, "the route table is all 14 routes");
    for (name, request) in cases {
        let anonymous = router.handle(request.clone()).await;
        assert_eq!(
            anonymous.status().as_u16(),
            401,
            "{name} without a credential: {}",
            String::from_utf8_lossy(&anonymous.stream_body())
        );
        let authorized = router
            .handle(request.with_header(
                "authorization",
                crate::http_stack::header_value("Bearer root"),
            ))
            .await;
        assert_eq!(
            authorized.status().as_u16(),
            200,
            "{name} with a credential: {}",
            String::from_utf8_lossy(&authorized.stream_body())
        );
    }
}

/// The negative control for G3: a principal without the grant is refused (403), so the 200 above
/// is the grant, not a guard that lets everyone through.
#[tokio::test]
async fn a_route_refuses_a_principal_without_the_grant() {
    let dir = scratch("auth-denied");
    let mut service = MlflowService::open(&dir).unwrap();
    let experiment_id = create(&mut service, "tiny");
    let run_id = open_run(&mut service, &experiment_id, "run-1", 1_700_000_000_000);
    let auth = MlflowAuth::ephemeral_edge("wh");
    auth.grant("mlflow", "write", "user:root").unwrap();
    let router = mlflow_router(MlflowState::new(service, auth));
    let (_, request) = route_cases(&run_id, &experiment_id)
        .into_iter()
        .find(|(name, _)| *name == "runs.log-metric")
        .unwrap();
    let refused = router
        .handle(request.with_header(
            "authorization",
            crate::http_stack::header_value("Bearer root"),
        ))
        .await;
    assert_eq!(
        refused.status().as_u16(),
        403,
        "the run write grant is missing"
    );
}

/// Write one run straight into the record, with or without a code digest, and return its key.
fn store_run(dir: &Path, run_id: &str, digest: Option<&str>) -> String {
    let mut writer =
        crate::experiment::ExperimentRecordWriter::open(dir).expect("the record opens");
    let mut fingerprint = crate::experiment::Fingerprint::new("tiny", "base", "ridge", "cfg", "ds");
    if let Some(digest) = digest {
        fingerprint = fingerprint.with_source_digest(digest);
    }
    let run = crate::experiment::RunRecord::new(
        run_id.to_string(),
        &fingerprint,
        "experiments-bin",
        "stdout",
    );
    let normalized = crate::experiment::NormalizedRun {
        run,
        attempts: Vec::new(),
        shards: Vec::new(),
        artifacts: Vec::new(),
        metrics: Vec::new(),
        annotations: Vec::new(),
        timeline: Vec::new(),
    };
    writer.record(normalized).expect("the run is written");
    writer.seal().expect("the record seals");
    fingerprint.key()
}

/// G1: a run recorded WITH a code digest must never answer "yes, already ran" to a query that
/// cannot say what code it means, nor to one naming different code — and must answer yes to the
/// query that names the same code.
#[test]
fn a_run_stored_with_a_code_digest_never_matches_a_query_without_one() {
    let dir = scratch("code-digest");
    let stored_key = store_run(&dir, "experiments-bin:run-1", Some("sha256:aaaa"));
    let service = MlflowService::open(&dir).expect("the record opens");

    let without = crate::experiment::Fingerprint::new("tiny", "base", "ridge", "cfg", "ds");
    assert_ne!(without.key(), stored_key);
    assert!(
        service.already_ran(&without).is_empty(),
        "a query without a code digest must not match a run recorded with one"
    );

    let different = without.clone().with_source_digest("sha256:bbbb");
    assert!(
        service.already_ran(&different).is_empty(),
        "different code is a different experiment"
    );

    let same = without.with_source_digest("sha256:aaaa");
    assert_eq!(
        service.already_ran(&same),
        vec!["experiments-bin:run-1".to_string()],
        "the same code is the same experiment"
    );
}

/// G1 (the legacy half): a run recorded before the column existed keeps the five-field key, so a
/// five-field query still finds it.
#[test]
fn a_legacy_run_without_a_code_digest_still_matches_a_legacy_query() {
    let dir = scratch("legacy-digest");
    let stored_key = store_run(&dir, "experiments-bin:run-2", None);
    let service = MlflowService::open(&dir).expect("the record opens");

    let legacy = crate::experiment::Fingerprint::new("tiny", "base", "ridge", "cfg", "ds");
    assert_eq!(legacy.key(), stored_key, "the legacy key is unchanged");
    assert_eq!(
        service.already_ran(&legacy),
        vec!["experiments-bin:run-2".to_string()]
    );
}

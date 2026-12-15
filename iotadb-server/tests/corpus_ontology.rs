//! Live-process contract tests: federation, fail-closed auth and SIGKILL persistence.
use iotadb::corpus_ingest::{ingest_records, IngestConfig, RawRecord};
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
        .join(format!("corpus-ontology-{}-{tag}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
}
fn corpus(dir: &Path, urls: &[&str]) {
    let docs=urls.iter().enumerate().map(|(i,url)|RawRecord {url:(*url).into(),warc_record_id:format!("urn:fixture:{i}"),warc_date:"2026-11-07T12:00:00Z".into(),html_or_text:format!("Climate science research in Australia fixture document {i}; marine weather ocean temperature forecast"),is_html:false,title:Some(format!("Climate science {i}"))});
    let c = ingest_records(
        docs,
        &IngestConfig {
            tld: Some(".au".into()),
            host_allowlist: None,
            n_shards: 2,
            shard_prefix: "crawl_shard".into(),
        },
    );
    c.seal_to(dir).unwrap();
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
async fn start(
    root: &Path,
    lake: &Path,
    peers: &str,
    auth: Option<&Path>,
    non_loopback: bool,
) -> Server {
    start_mode(root, lake, peers, auth, non_loopback, false).await
}
async fn start_mode(
    root: &Path,
    lake: &Path,
    peers: &str,
    auth: Option<&Path>,
    non_loopback: bool,
    ephemeral: bool,
) -> Server {
    start_config(root, lake, peers, auth, non_loopback, ephemeral, &[]).await
}
async fn start_config(
    root: &Path,
    lake: &Path,
    peers: &str,
    auth: Option<&Path>,
    non_loopback: bool,
    ephemeral: bool,
    overrides: &[(&str, &str)],
) -> Server {
    let ports = [port(), port(), port()];
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
    cmd.args(ports.map(|p| p.to_string()))
        .env_clear()
        .env("IOTADB_DATA_DIR", root)
        .env("IOTADB_LAKE_DIR", lake)
        .env("IOTADB_CLUSTER_PEERS", peers)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    if ephemeral {
        cmd.env_remove("IOTADB_DATA_DIR")
            .env("IOTADB_EPHEMERAL", "1");
    }
    if let Some(auth) = auth {
        cmd.env("IOTADB_KLEIS_DIR", auth)
            .env("IOTADB_AUTH_TENANT", "acme");
    } else {
        cmd.env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        );
    }
    if non_loopback {
        cmd.env("IOTADB_BIND", "0.0.0.0")
            .env("IOTADB_ALLOW_NON_LOOPBACK_BIND", "0.0.0.0");
    }
    cmd.envs(overrides.iter().copied());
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
async fn bad(base: &str, path: &str) -> StatusCode {
    Client::new()
        .get(format!("{base}{path}"))
        .send()
        .await
        .unwrap()
        .status()
}
async fn get(base: &str, path: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let r = Client::new()
            .get(format!("{base}{path}"))
            .send()
            .await
            .unwrap();
        let status = r.status();
        let v: Value = serde_json::from_slice(&r.bytes().await).unwrap();
        if status == StatusCode::SERVICE_UNAVAILABLE
            && ["warming", "busy"].contains(&v["status"].as_str().unwrap_or(""))
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{path}: {v}");
        return v;
    }
}
async fn post(base: &str, path: &str, body: Value) -> Value {
    let r = Client::new()
        .post(format!("{base}{path}"))
        .header(
            "content-type",
            iotadb::http_stack::header_value("application/json"),
        )
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = r.status();
    let v: Value = serde_json::from_slice(&r.bytes().await).unwrap();
    assert_eq!(status, StatusCode::OK, "{path}: {v}");
    v
}

#[tokio::test]
async fn catalog_capacity_never_prevents_listener_startup_or_other_apis() {
    let root = scratch("capacity");
    let lake = root.join("lake");
    corpus(
        &lake,
        &[
            "https://one.com.au/a",
            "https://two.gov.au/b",
            "https://three.edu.au/c",
        ],
    );
    for (tag, overrides) in [
        ("domains", vec![("IOTADB_CATALOG_MAX_DOMAINS", "2")]),
        ("hosts", vec![("IOTADB_CATALOG_MAX_HOSTS", "2")]),
    ] {
        let server = start_config(&root.join(tag), &lake, "", None, false, false, &overrides).await;
        assert!(
            !get(&server.base, "/lake/search?q=climate").await["results"]
                .as_array()
                .unwrap()
                .is_empty()
        );
        assert_eq!(get(&server.base, "/lake/pages").await["total_pages"], 3);
        assert!(get(&server.base, "/ontology/v1/ontologies").await["items"]
            .as_array()
            .unwrap()
            .is_empty());
        for path in ["/readyz", "/metrics", "/version"] {
            let r = Client::new()
                .get(format!("{}{path}", server.base))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), StatusCode::OK);
        }
        for path in ["/lake/stats", "/lake/domains"] {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let r = Client::new()
                    .get(format!("{}{path}", server.base))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
                let v: Value = serde_json::from_slice(&r.bytes().await).unwrap();
                if v["status"] == "capacity_exceeded" {
                    assert!(v.get("total_docs").is_none());
                    break;
                }
                assert_eq!(v["status"], "warming");
                assert!(Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        post(&server.base, "/lake/reload", json!({})).await;
        assert!(
            !get(&server.base, "/lake/search?q=climate").await["results"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn federated_catalog_pages_and_transforms() {
    let root = scratch("federated");
    let a = root.join("lake-a");
    let b = root.join("lake-b");
    corpus(
        &a,
        &[
            "https://www.acme.com.au/en/a",
            "https://bom.gov.au/en/weather",
            "https://uni.edu.au/en/course",
        ],
    );
    corpus(
        &b,
        &[
            "https://data.acme.com.au/en/b",
            "https://www.acme.com.au/en/c",
            "https://csiro.au/en/about",
        ],
    );
    let peer = start(&root.join("peer"), &b, "", None, false).await;
    let node = start(&root.join("node"), &a, &peer.base, None, false).await;
    let stats = get(&node.base, "/lake/stats").await;
    assert_eq!(stats["total_docs"], 6);
    assert_eq!(stats["unique_domains"], 4);
    assert_eq!(stats["unique_hosts"], 5);
    assert_eq!(stats["peers_queried"], 1);
    assert_eq!(stats["peers_failed"], 0);
    assert_eq!(
        get(&node.base, "/lake/crawl_shard/stats").await["total_docs"],
        6
    );
    let domains = get(&node.base, "/lake/domains?sort=pages_desc&limit=1").await;
    assert_eq!(domains["total_domains"], 4);
    assert_eq!(domains["items"][0]["domain"], "acme.com.au");
    assert_eq!(domains["items"][0]["page_count"], 3);
    assert_eq!(domains["items"][0]["host_count"], 2);
    assert_eq!(
        get(&node.base, "/lake/domains?tld=.gov.au&q=bom").await["items"][0]["domain"],
        "bom.gov.au"
    );
    // The dotless form callers also send must return the same rows as the dot form — the
    // catalog stores tlds dot-prefixed, and an exact compare used to zero out every dotless
    // query for a tld the corpus demonstrably holds.
    assert_eq!(
        get(&node.base, "/lake/domains?tld=gov.au&q=bom").await["items"][0]["domain"],
        "bom.gov.au"
    );
    assert_eq!(
        get(&node.base, "/lake/domains?tld=gov.au").await["total_domains"],
        get(&node.base, "/lake/domains?tld=.gov.au").await["total_domains"]
    );
    assert_eq!(
        get(&node.base, "/lake/domains?tld=.edu.au").await["items"][0]["domain"],
        "uni.edu.au"
    );
    let page = get(
        &node.base,
        "/lake/pages?domain=acme.com.au&path_prefix=/en/&limit=1&offset=1",
    )
    .await;
    assert_eq!(page["total_pages"], 3);
    assert_eq!(page["returned"], 1);
    assert_eq!(page["items"][0]["domain"], "acme.com.au");
    assert!(page["path_prefixes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["prefix"] == "/en/" && p["page_count"] == 3));
    for format in ["json", "jsonl", "csv", "markdown"] {
        let t=post(&node.base,"/lake/transform",json!({"query":"climate","domain":"acme.com.au","path_prefix":"/en/","limit":100,"operations":[{"op":"filter","field":"title","contains":"Climate"},{"op":"dedupe","by":"url"},{"op":"extract_regex","source":"url","pattern":"/([a-z]+)/","target":"section"},{"op":"project","fields":["domain","section"]},{"op":"group_by","field":"domain"}],"format":format})).await;
        assert_eq!(t["matched_pages"], 3);
        assert_eq!(t["output_rows"], 1);
        assert_eq!(t["rows"][0]["count"], 3);
        assert!(!t["exported_text"].as_str().unwrap().is_empty());
    }
    for method in ["get", "post"] {
        let hits = if method == "get" {
            get(
                &node.base,
                "/lake/search?q=climate&domain=acme.com.au&tld=.com.au",
            )
            .await
        } else {
            post(
                &node.base,
                "/lake/search",
                json!({"query":"climate","domain":"acme.com.au","tld":".com.au"}),
            )
            .await
        };
        assert!(!hits["results"].as_array().unwrap().is_empty());
        assert!(hits["results"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["canonical_url"].as_str().unwrap().contains("acme.com.au")));
    }
    // The dotless tld form must filter search exactly like the dot form (GET and POST).
    for form in ["com.au", "COM.au"] {
        let hits = get(
            &node.base,
            &format!("/lake/search?q=climate&domain=acme.com.au&tld={form}"),
        )
        .await;
        assert!(
            !hits["results"].as_array().unwrap().is_empty(),
            "dotless tld {form} returned no rows"
        );
        let posted = post(
            &node.base,
            "/lake/search",
            json!({"query":"climate","domain":"acme.com.au","tld":form}),
        )
        .await;
        assert!(!posted["results"].as_array().unwrap().is_empty());
    }
    let r = Client::new()
        .get(format!("{}/lake/stats", node.base))
        .header(
            "x-iotadb-internal-hop",
            iotadb::http_stack::header_value("anything"),
        )
        .send()
        .await
        .unwrap();
    let hop: Value = serde_json::from_slice(&r.bytes().await).unwrap();
    assert_eq!(hop["total_docs"], 3);
    assert_eq!(hop["peers_queried"], 0);
    // Reload refreshes the catalog, not just the BM25 reader.
    let replacement = root.join("delta");
    corpus(&replacement, &["https://new.org.au/a"]);
    let delta = iotadb::load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, &replacement)
        .unwrap()
        .unwrap();
    let mut current = iotadb::load_from_dir(64 * 1024, 256 * 1024, 1024 * 1024, &a)
        .unwrap()
        .unwrap();
    for name in delta.list_refs() {
        let bytes = delta.checkout(&delta.resolve_ref(&name).unwrap()).unwrap();
        current.commit(&format!("crawl_shard_added_{name}"), &bytes);
    }
    iotadb::seal_to_dir(&current, &a).unwrap();
    post(&node.base, "/lake/reload", json!({})).await;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let stats = get(&node.base, "/lake/stats").await;
        assert!([6, 7].contains(&stats["total_docs"].as_u64().unwrap()));
        if stats["total_docs"] == 7 {
            break;
        }
        assert!(Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn native_ontology_lifecycle_survives_sigkill() {
    let root = scratch("lifecycle");
    let lake = root.join("lake");
    let data = root.join("data");
    corpus(
        &lake,
        &[
            "https://www.csiro.au/en/about",
            "https://data.csiro.au/en/climate",
        ],
    );
    let server = start(&data, &lake, "", None, false).await;
    let definition = json!({"id":"science","name":"Science","description":"Corpus-derived graph","object_types":[{"name":"Site","properties":["url","domain"]},{"name":"Topic","properties":["label"]}],"link_types":[{"name":"contains","from_type":"Site","to_type":"Site"},{"name":"has_topic","from_type":"Site","to_type":"Topic"}]});
    assert_eq!(
        post(&server.base, "/ontology/v1/ontologies", definition).await["id"],
        "science"
    );
    let materialize = json!({"source":{"query":"climate","domain":"csiro.au","limit":20},"rules":[{"kind":"domain_site_pages","entity_type":"Site","link_type":"contains"},{"kind":"regex_entity","entity_type":"Topic","field":"url","pattern":"/(en)/","link_type":"has_topic"},{"kind":"keyword_topic","entity_type":"Topic","field":"title","pattern":"Climate","label":"Climate","link_type":"has_topic"}]});
    let result = post(
        &server.base,
        "/ontology/v1/ontologies/science/materialize",
        materialize.clone(),
    )
    .await;
    assert_eq!(result["pages_scanned"], 2);
    assert!(result["entities_created"].as_u64().unwrap() > 0);
    assert!(result["links_created"].as_u64().unwrap() > 0);
    assert!(result["provenance_records"].as_u64().unwrap() > 0);
    let entities = get(
        &server.base,
        "/ontology/v1/ontologies/science/entities?type=Site&limit=50",
    )
    .await;
    let count = entities["total"].as_u64().unwrap();
    assert!(count >= 4);
    assert!(entities["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["provenance"][0]["url"]
            .as_str()
            .unwrap()
            .starts_with("https://")));
    let relations = get(&server.base, "/ontology/v1/ontologies/science/relations").await;
    assert!(relations["total"].as_u64().unwrap() > 0);
    assert!(relations["items"][0]["provenance_url"]
        .as_str()
        .unwrap()
        .starts_with("https://"));
    // Explorer subgraph: bounded sample, totals from the document, neighbours around an entity.
    let base = server.base.clone();
    let g = |q: &str| {
        let path = format!("/ontology/v1/ontologies/science/graph{q}");
        let base = base.clone();
        async move { get(&base, &path).await }
    };
    let all = g("?limit=500").await;
    let total_nodes = all["total_nodes"].as_u64().unwrap();
    assert_eq!(all["total_edges"], relations["total"]);
    assert_eq!(all["nodes"].as_array().unwrap().len() as u64, total_nodes);
    assert_eq!(
        all["edges"].as_array().unwrap().len() as u64,
        relations["total"].as_u64().unwrap()
    );
    let two = g("?limit=2").await;
    assert_eq!(two["nodes"].as_array().unwrap().len(), 2);
    assert_eq!(two["total_nodes"].as_u64().unwrap(), total_nodes);
    let types = |v: &Value| -> std::collections::BTreeSet<String> {
        v["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n["entity_type"].as_str().unwrap().to_string())
            .collect()
    };
    assert_eq!(
        types(&two).len(),
        2,
        "a 2-node sample spans both types, not the first two of one type"
    );
    let topics = g("?limit=500&type=Topic").await;
    assert!(topics["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|n| n["entity_type"] == "Topic"));
    assert_ne!(topics["nodes"], all["nodes"]);
    let linked = all["edges"][0]["from_id"].as_str().unwrap().to_string();
    let other = all["edges"][0]["to_id"].as_str().unwrap().to_string();
    let around = g(&format!("?around={linked}")).await;
    assert_eq!(around["nodes"][0]["id"], linked.as_str());
    assert!(around["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n["id"] == other.as_str()));
    let capped = g(&format!("?around={linked}&limit=1")).await;
    assert_eq!(capped["nodes"].as_array().unwrap().len(), 1);
    assert!(
        capped["neighbour_total"].as_u64().unwrap() >= 1,
        "more neighbours exist than were loaded"
    );
    assert_eq!(
        bad(
            &server.base,
            "/ontology/v1/ontologies/science/graph?around=nope"
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        bad(
            &server.base,
            "/ontology/v1/ontologies/science/graph?limit=0"
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        bad(
            &server.base,
            "/ontology/v1/ontologies/science/graph?limit=501"
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    let repeat = post(
        &server.base,
        "/ontology/v1/ontologies/science/materialize",
        materialize,
    )
    .await;
    assert_eq!(repeat["entities_created"], 0);
    assert_eq!(repeat["links_created"], 0);
    assert_eq!(repeat["provenance_records"], 0);
    drop(server); // Child::kill is SIGKILL: no graceful flush can rescue an ephemeral implementation.
    let restarted = start(&data, &lake, "", None, false).await;
    assert_eq!(
        get(
            &restarted.base,
            "/ontology/v1/ontologies/science/entities?type=Site"
        )
        .await["total"],
        count
    );
    assert_eq!(
        get(&restarted.base, "/ontology/v1/ontologies").await["items"][0]["id"],
        "science"
    );
    assert!(
        get(&restarted.base, "/ontology/v1/ontologies/science").await["provenance_count"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert!(!get(
        &restarted.base,
        "/ontology/v1/ontologies/science/export?format=json"
    )
    .await["entities"]
        .as_array()
        .unwrap()
        .is_empty());
    for format in ["turtle", "owl"] {
        let v = get(
            &restarted.base,
            &format!("/ontology/v1/ontologies/science/export?format={format}"),
        )
        .await;
        let text = v["exported_text"].as_str().unwrap();
        assert!(text.contains("http://www.w3.org/2002/07/owl#Class"));
        assert!(text.contains("<urn:iotadb:ontology:science#Site>"));
        assert!(text.contains("<https://www.csiro.au/en/about>"));
        assert!(text.contains("wasDerivedFrom"));
    }
}

#[tokio::test]
async fn ephemeral_restart_is_a_negative_control_and_bounds_reject() {
    let root = scratch("ephemeral-control");
    let lake = root.join("lake");
    corpus(&lake, &["https://csiro.au/a"]);
    let server = start_mode(&root, &lake, "", None, false, true).await;
    post(
        &server.base,
        "/ontology/v1/ontologies",
        json!({"id":"control","name":"Ephemeral control","object_types":[],"link_types":[]}),
    )
    .await;
    assert_eq!(
        get(&server.base, "/ontology/v1/ontologies").await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    for body in [
        json!({"limit":2001,"operations":[]}),
        json!({"limit":1,"operations":[{"op":"extract_regex","source":"url","pattern":"a".repeat(1025),"target":"x"}]}),
        json!({"operations":[],"format":"unsupported"}),
    ] {
        let r = Client::new()
            .post(format!("{}/lake/transform", server.base))
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    }
    drop(server);
    let restarted = start_mode(&root, &lake, "", None, false, true).await;
    // The identical survival assertion used above cannot pass on the RAM-only control.
    assert_ne!(
        get(&restarted.base, "/ontology/v1/ontologies").await["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn every_new_route_fails_closed_on_non_loopback() {
    let root = scratch("auth");
    let lake = root.join("lake");
    corpus(&lake, &["https://csiro.au/a"]);
    let keys = root.join("kleis");
    let keyfile = root.join("test.key");
    let out = Command::new(env!("CARGO_BIN_EXE_iotadb-mint-key"))
        .args([
            keys.to_str().unwrap(),
            "acme",
            "fixture",
            keyfile.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let server = start(&root.join("data"), &lake, "", Some(&keys), true).await;
    for path in [
        "/lake/stats",
        "/lake/crawl_shard/stats",
        "/lake/domains",
        "/lake/pages",
        "/lake/crawl_shard/catalog",
        "/ontology/v1/ontologies",
        "/ontology/v1/ontologies/test",
        "/ontology/v1/ontologies/test/entities",
        "/ontology/v1/ontologies/test/relations",
        "/ontology/v1/ontologies/test/export",
    ] {
        let r = Client::new()
            .get(format!("{}{path}", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    for path in [
        "/lake/transform",
        "/ontology/v1/ontologies",
        "/ontology/v1/ontologies/test/materialize",
    ] {
        let r = Client::new()
            .post(format!("{}{path}", server.base))
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
    let token = std::fs::read_to_string(keyfile).unwrap();
    let r = Client::new()
        .get(format!("{}/lake/stats", server.base))
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {}", token.trim())),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
}

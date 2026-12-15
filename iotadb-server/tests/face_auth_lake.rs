//! The lake faces of the REAL, authenticated server process: `/lake/:collection/search` (HTTP Bearer) and the `/s3`
//! object store (AWS SigV4 whose access key id is the iotaDB key), each with a refusal control; the ingest's own S3
//! publish path against the gated server; and a lake that cannot be loaded stops the server instead of starting it empty.
//!
//! Keys are minted by the real `iotadb-mint-key` binary into a file and read back from that file, like a deployment.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use iotadb::corpus_ingest::{ingest_records, IngestConfig, RawRecord, ShardedCorpus};
use iotadb::http_stack::{Client, StatusCode};
use iotadb::s3_loop::Client as S3Client;

const TENANT: &str = "acme";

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
        .join(format!("face-auth-lake-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

/// Mint a key into `<dir>/<name>.key`-style file `file` with the real binary; returns the key (read from the file).
fn mint(kleis_dir: &Path, name: &str, file: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_iotadb-mint-key"))
        .args([
            kleis_dir.to_str().unwrap(),
            TENANT,
            name,
            file.to_str().unwrap(),
        ])
        .output()
        .expect("run iotadb-mint-key");
    assert!(
        out.status.success(),
        "mint failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let key = std::fs::read_to_string(file).unwrap();
    // The command must not echo the key.
    assert!(!String::from_utf8_lossy(&out.stdout).contains(key.trim()));
    assert!(!String::from_utf8_lossy(&out.stderr).contains(key.trim()));
    key.trim().to_string()
}

fn corpus() -> ShardedCorpus {
    let docs = vec![
        RawRecord {
            url: "https://bom.gov.au/cyclone/forecast".to_string(),
            warc_record_id: "urn:uuid:warc-bom-101".to_string(),
            warc_date: "2026-11-28T05:00:00Z".to_string(),
            html_or_text: "<html><head><title>Bureau of Meteorology Cyclone Warning</title></head><body><h1>Category 5 Severe Tropical Cyclone Alert</h1><p>High impact destructive winds and storm surge warning for coastal Queensland.</p></body></html>".to_string(),
            is_html: true,
            title: None,
        },
        RawRecord {
            url: "https://csiro.au/climate/marine".to_string(),
            warc_record_id: "urn:uuid:warc-csiro-102".to_string(),
            warc_date: "2026-11-28T05:05:00Z".to_string(),
            html_or_text: "<html><head><title>CSIRO Climate Marine Ecology</title></head><body><h1>Great Barrier Reef Coral Resilience</h1><p>Monitoring ocean temperature variations and marine heatwave anomalies.</p></body></html>".to_string(),
            is_html: true,
            title: None,
        },
    ];
    let config = IngestConfig {
        tld: Some(".au".to_string()),
        host_allowlist: None,
        n_shards: 2,
        shard_prefix: "crawl_shard".to_string(),
    };
    ingest_records(docs, &config)
}

struct Server {
    child: Child,
    base: String,
    http: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(kleis_dir: &Path, lake_dir: &Path, ports: [u16; 3]) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
    cmd.args(ports.map(|p| p.to_string()))
        .env_clear()
        .env("IOTADB_EPHEMERAL", "1")
        .env("IOTADB_KLEIS_DIR", kleis_dir)
        .env("IOTADB_AUTH_TENANT", TENANT)
        .env("IOTADB_LAKE_DIR", lake_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    cmd
}

async fn start(kleis_dir: &Path, lake_dir: &Path) -> Server {
    start_with(kleis_dir, lake_dir, &[]).await
}

async fn start_with(kleis_dir: &Path, lake_dir: &Path, env: &[(&str, String)]) -> Server {
    let ports = [free_port(), free_port(), free_port()];
    let mut child = command(kleis_dir, lake_dir, ports)
        .envs(env.iter().map(|(k, v)| (*k, v)))
        .spawn()
        .expect("spawn iotadb-server");
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            panic!("iotadb-server exited early: {status}");
        }
        if std::net::TcpStream::connect(("127.0.0.1", ports[0])).is_ok() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "iotadb-server did not start in time"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Server {
        child,
        base: format!("http://127.0.0.1:{}", ports[0]),
        http: ports[0],
    }
}

async fn status(c: &Client, url: &str, bearer: Option<&str>) -> StatusCode {
    let mut req = c.get(url);
    if let Some(k) = bearer {
        req = req.header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {k}").as_str()),
        );
    }
    req.send().await.unwrap().status()
}

fn one_doc(host: &str, word: &str) -> ShardedCorpus {
    ingest_records(
        vec![RawRecord {
            url: format!("https://{host}.au/article"),
            warc_record_id: format!("urn:{host}"),
            warc_date: "2026-12-03".into(),
            html_or_text: format!("Australian cyclone {word} forecast"),
            is_html: false,
            title: Some(word.into()),
        }],
        &IngestConfig {
            tld: Some(".au".into()),
            n_shards: 1,
            shard_prefix: "crawl_shard".into(),
            host_allowlist: None,
        },
    )
}

async fn search_json(c: &Client, server: &Server, key: &str, hop: bool) -> serde_json::Value {
    let mut req = c
        .get(format!(
            "{}/lake/crawl_shard/search?q=cyclone&limit=10",
            server.base
        ))
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {key}")),
        );
    if hop {
        req = req.header("x-iotadb-hop", iotadb::http_stack::header_value("1"));
    }
    let response = req.send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&response.bytes().await).unwrap()
}

#[tokio::test]
async fn operational_endpoints_remain_authenticated_and_reload_is_counted() {
    let root = scratch("operations");
    let kleis = root.join("kleis");
    std::fs::create_dir_all(&kleis).unwrap();
    let key = mint(&kleis, "metrics", &root.join("metrics.key"));
    let lake = root.join("lake");
    corpus().seal_to(&lake).unwrap();
    let server = start_with(
        &kleis,
        &lake,
        &[
            ("IOTADB_NODE_ROLE", "query".into()),
            ("IOTADB_BIND", "0.0.0.0".into()),
            ("IOTADB_ALLOW_NON_LOOPBACK_BIND", "0.0.0.0".into()),
        ],
    )
    .await;
    let c = Client::new();
    for path in ["/metrics", "/version", "/readyz"] {
        let url = format!("{}{path}", server.base);
        assert_eq!(status(&c, &url, None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            status(&c, &url, Some("invalid")).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(status(&c, &url, Some(&key)).await, StatusCode::OK);
    }
    let _ = search_json(&c, &server, &key, true).await;
    let reload = c
        .post(format!("{}/lake/reload", server.base))
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {key}")),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(reload.status(), StatusCode::OK);
    let v = c
        .get(format!("{}/version", server.base))
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {key}")),
        )
        .send()
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&v.bytes().await).unwrap();
    assert_eq!(v["draining"], false);
    assert_eq!(v["node_role"], "query");
    assert!(v["git_sha"].as_str().unwrap().len() >= 7);
    let response = c
        .get(format!("{}/metrics", server.base))
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {key}")),
        )
        .send()
        .await
        .unwrap();
    let text = String::from_utf8(response.bytes().await.to_vec()).unwrap();
    for expected in [
        "iotadb_draining 0",
        "iotadb_lake_reload_total 1",
        "iotadb_http_refused_total 6",
        "iotadb_search_requests_total{status=\"200\"} 1",
        "iotadb_search_duration_seconds_count 1",
        "iotadb_lake_refs_count 2",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signals_drain_inflight_search_and_exit_zero_by_deadline() {
    use iotadb::http_stack::{Method, Response, Router};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn read_response(stream: &mut tokio::net::TcpStream) -> String {
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).await.unwrap();
            bytes.push(byte[0]);
            assert!(bytes.len() < 8192);
        }
        let header = String::from_utf8(bytes.clone()).unwrap();
        let length: usize = header
            .lines()
            .find_map(|l| {
                l.split_once(':')
                    .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .map(|(_, v)| v.trim().parse().unwrap())
            })
            .unwrap();
        let mut body = vec![0; length];
        stream.read_exact(&mut body).await.unwrap();
        bytes.extend(body);
        String::from_utf8(bytes).unwrap()
    }
    for signal in ["-TERM", "-INT"] {
        let root = scratch(if signal == "-TERM" { "term" } else { "int" });
        let kleis = root.join("kleis");
        std::fs::create_dir_all(&kleis).unwrap();
        let key = mint(&kleis, "drain", &root.join("drain.key"));
        let lake = root.join("lake");
        corpus().seal_to(&lake).unwrap();
        let entered = Arc::new(AtomicBool::new(false));
        let flag = entered.clone();
        let peer_port = free_port();
        let peer = tokio::spawn(iotadb::http_stack::serve(
            ("127.0.0.1", peer_port),
            Router::new().route(Method::POST, "/lake/crawl_shard/search", move |_| {
                let flag = flag.clone();
                async move {
                    flag.store(true, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    Response::new(StatusCode::OK, b"{\"results\":[]}".to_vec())
                }
            }),
        ));
        let mut server = start_with(
            &kleis,
            &lake,
            &[
                (
                    "IOTADB_CLUSTER_PEERS",
                    format!("http://127.0.0.1:{peer_port}"),
                ),
                ("IOTADB_DRAIN_SECS", "2".into()),
            ],
        )
        .await;
        // Keep a pre-existing HTTP connection for readiness while the listener is closed.
        let mut ready = tokio::net::TcpStream::connect(("127.0.0.1", server.http))
            .await
            .unwrap();
        let request = format!(
            "GET /readyz HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\n\r\n"
        );
        ready.write_all(request.as_bytes()).await.unwrap();
        assert!(read_response(&mut ready).await.starts_with("HTTP/1.1 200"));
        let base = server.base.clone();
        let search_key = key.clone();
        let search = tokio::spawn(async move {
            Client::new()
                .get(format!("{base}/lake/crawl_shard/search?q=cyclone"))
                .header(
                    "authorization",
                    iotadb::http_stack::header_value(format!("Bearer {search_key}")),
                )
                .send()
                .await
                .unwrap()
                .bytes()
                .await
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        while !entered.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(Command::new("kill")
            .args([signal, &server.child.id().to_string()])
            .status()
            .unwrap()
            .success());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", server.http))
                .await
                .is_err(),
            "listener must stop accepting"
        );
        ready.write_all(request.as_bytes()).await.unwrap();
        assert!(read_response(&mut ready).await.starts_with("HTTP/1.1 503"));
        for (path, expected) in [
            ("/metrics", "iotadb_draining 1"),
            ("/version", "\"draining\":true"),
        ] {
            ready.write_all(format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {key}\r\n\r\n").as_bytes()).await.unwrap();
            assert!(read_response(&mut ready).await.contains(expected));
        }
        ready
            .write_all(b"GET /readyz HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        assert!(read_response(&mut ready).await.starts_with("HTTP/1.1 401"));
        let body = search.await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["peers_responded"], 1);
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            if let Some(status) = server.child.try_wait().unwrap() {
                assert!(status.success(), "{status}");
                break;
            }
            assert!(Instant::now() < deadline, "drain exceeded timeout");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        peer.abort();
    }
}

#[tokio::test]
async fn authenticated_cluster_reload_and_offline_peer() {
    let root = scratch("cluster");
    let kleis = root.join("kleis");
    std::fs::create_dir_all(&kleis).unwrap();
    let keyfile = root.join("peer.key");
    let key = mint(&kleis, "peer", &keyfile);
    let a = root.join("a");
    let b = root.join("b");
    one_doc("weather", "queensland").seal_to(&a).unwrap();
    one_doc("science", "darwin").seal_to(&b).unwrap();
    // Each process owns its own kleis replica; never share the exclusive LOCK.
    fn copy_tree(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let dest = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy_tree(&entry.path(), &dest);
            } else {
                std::fs::copy(entry.path(), dest).unwrap();
            }
        }
    }
    let peer_kleis = root.join("peer-kleis");
    copy_tree(&kleis, &peer_kleis);
    let peer = start_with(
        &peer_kleis,
        &b,
        &[("IOTADB_CLUSTER_PEERS", "http://127.0.0.1:1".into())],
    )
    .await;
    let coordinator = start_with(
        &kleis,
        &a,
        &[
            ("IOTADB_NODE_ROLE", "coordinator".into()),
            (
                "IOTADB_CLUSTER_PEERS",
                format!("{},http://127.0.0.1:1", peer.base),
            ),
            ("IOTADB_PEER_KEY_FILE", keyfile.to_str().unwrap().into()),
            ("IOTADB_PEER_TIMEOUT_MS", "200".into()),
        ],
    )
    .await;
    let c = Client::new();
    assert_eq!(
        status(
            &c,
            &format!("{}/lake/search?q=cyclone", coordinator.base),
            None
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    let merged = search_json(&c, &coordinator, &key, false).await;
    assert_eq!(merged["total"], 2);
    assert_eq!(merged["peers_queried"], 2);
    assert_eq!(merged["peers_responded"], 1);
    // Two warnings: the offline peer's transport error, and the REACHABLE peer's scan fallback
    // — a peer that answered by walking (no directory there) is surfaced in the merged
    // response instead of being silently discarded.
    let warnings = merged["warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 2);
    assert!(warnings
        .iter()
        .any(|w| w.as_str().unwrap().contains("transport error")));
    assert!(warnings
        .iter()
        .any(|w| w.as_str().unwrap().contains("scan fallback")));
    let local = search_json(&c, &coordinator, &key, true).await;
    assert_eq!(local["total"], 1);
    assert_eq!(local["peers_queried"], 0);
    // The peer itself is configured with an offline peer: a hop request must not fan out.
    assert_eq!(search_json(&c, &peer, &key, true).await["peers_queried"], 0);
    let post = c
        .post(format!("{}/lake/search", coordinator.base))
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {key}")),
        )
        .body(r#"{"query":"cyclone","limit":10}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&post.bytes().await).unwrap()["total"],
        2
    );
    let forbidden = c
        .put(format!("{}/s3/b/k", coordinator.base))
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {key}")),
        )
        .body("no write")
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), StatusCode::NOT_FOUND);

    // Seal another shard externally, reload without restarting, then corrupt manifests.
    let mut addition = one_doc("newweather", "brisbane");
    // Absorb the old snapshot and add a distinct ref so both disjoint shards stay live.
    let mut old = iotadb::load_from_dir(64, 256, 1024, &a).unwrap().unwrap();
    let name = addition
        .lake
        .list_refs()
        .into_iter()
        .find(|r| r.starts_with("crawl_shard"))
        .unwrap();
    let head = addition.lake.resolve_ref(&name).unwrap();
    old.absorb(&addition.lake);
    assert!(old.fork_ref("crawl_shard_extra", &head));
    addition.lake = old;
    addition.seal_to(&a).unwrap();
    assert_eq!(search_json(&c, &coordinator, &key, true).await["total"], 1);
    let reload_url = format!("{}/lake/reload", coordinator.base);
    assert_eq!(
        c.post(&reload_url).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let reloaded = c
        .post(&reload_url)
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {key}")),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(reloaded.status(), StatusCode::OK);
    let info: serde_json::Value = serde_json::from_slice(&reloaded.bytes().await).unwrap();
    assert!(info["refs_count"].as_u64().unwrap() >= 2);
    assert!(info["reload_ms"].is_number());
    let healthy_hits = search_json(&c, &coordinator, &key, true).await;
    assert_eq!(healthy_hits["total"], 2);
    std::fs::write(a.join("manifests"), b"corrupt\n").unwrap();
    assert_eq!(
        c.post(&reload_url)
            .header(
                "authorization",
                iotadb::http_stack::header_value(format!("Bearer {key}"))
            )
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
    assert_eq!(
        search_json(&c, &coordinator, &key, true).await["results"],
        healthy_hits["results"]
    );
    eprintln!("CLUSTER: 2 queried, 1 responded, 2 disjoint hits, 1 offline warning; hop=0 peers; corrupt reload retained healthy results");
}

#[tokio::test]
async fn refs_watcher_reloads_without_restart() {
    let root = scratch("watcher");
    let kleis = root.join("kleis");
    let lake = root.join("lake");
    std::fs::create_dir_all(&kleis).unwrap();
    let key = mint(&kleis, "watch", &root.join("watch.key"));
    one_doc("original", "queensland").seal_to(&lake).unwrap();
    let server = start_with(&kleis, &lake, &[("IOTADB_LAKE_WATCH_SECS", "1".into())]).await;
    // Ensure the watcher has read the baseline refs before changing the directory.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let mut old = iotadb::load_from_dir(64, 256, 1024, &lake)
        .unwrap()
        .unwrap();
    let extra = one_doc("watched", "darwin");
    let name = extra.shard_refs[0].clone();
    let head = extra.lake.resolve_ref(&name).unwrap();
    old.absorb(&extra.lake);
    assert!(old.fork_ref("crawl_shard_watched", &head));
    iotadb::seal_to_dir(&old, &lake).unwrap();
    let c = Client::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let value = search_json(&c, &server, &key, true).await;
        if value["total"] == 2 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "watcher did not publish new refs"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    std::fs::write(lake.join("refs"), "bad-ref\tmissing-version\n").unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(search_json(&c, &server, &key, true).await["total"], 2);
}

#[tokio::test]
async fn publish_through_authenticated_s3_base_path() {
    let root = scratch("base-path");
    let kleis = root.join("kleis");
    let lake = root.join("lake");
    std::fs::create_dir_all(&kleis).unwrap();
    let keyfile = root.join("publisher.key");
    let key = mint(&kleis, "publisher", &keyfile);
    corpus().seal_to(&lake).unwrap();
    let server = start(&kleis, &lake).await;
    let endpoint = format!("{}/s3", server.base);
    let path = keyfile.clone();
    let published = tokio::task::spawn_blocking(move || {
        let mut client =
            S3Client::from_endpoint(&endpoint, "published", "test-id", "test-secret", "auto", 2)
                .unwrap();
        client.set_bearer_key_file(&path).unwrap();
        let mut stats = iotadb::s3_loop::Stats::default();
        corpus().publish_to_s3(&client, &mut stats).unwrap();
        assert!(stats.requests > 0);
        stats.requests
    })
    .await
    .unwrap();
    let c = Client::new();
    // Verify LIST after publishing (ref padding is an implementation detail).
    let response = c
        .get(format!(
            "{}/s3/published/?list-type=2&prefix=refs/",
            server.base
        ))
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {key}")),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.bytes().await;
    assert!(String::from_utf8_lossy(&bytes).contains("crawl_shard"));
    eprintln!(
        "S3 BASE PATH: authenticated publish issued {published} requests; refs listed through /s3"
    );
}

#[tokio::test]
async fn lake_search_and_s3_need_the_key_and_sigv4_with_the_minted_key_works() {
    let root = scratch("auth");
    let kleis = root.join("kleis");
    let lake = root.join("lake");
    std::fs::create_dir_all(&kleis).unwrap();
    let keyfile = root.join("ingest-key");
    let key = mint(&kleis, "ingest", &keyfile);
    corpus().seal_to(&lake).unwrap();

    let server = start(&kleis, &lake).await;
    let c = Client::new();

    // /lake/:collection/search: HTTP Bearer.
    let search = format!("{}/lake/crawl_shard/search?q=cyclone&limit=5", server.base);
    assert_eq!(status(&c, &search, None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(
        status(&c, &search, Some("tc_wrong")).await,
        StatusCode::UNAUTHORIZED
    );
    let resp = c
        .get(&search)
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("Bearer {key}").as_str()),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(&resp.bytes().await).unwrap();
    assert!(
        body["total"].as_u64().unwrap() >= 1,
        "authenticated search finds the document: {body}"
    );
    assert_eq!(
        body["results"][0]["canonical_url"],
        "https://bom.gov.au/cyclone/forecast"
    );

    // /s3: no credential and a wrong SigV4 access key id are refused; a Bearer works too.
    let s3 = format!("{}/s3/", server.base);
    assert_eq!(status(&c, &s3, None).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status(&c, &s3, Some(&key)).await, StatusCode::OK);

    // A real SigV4-signed object PUT/GET (the signer is the ingest's own, `s3_loop`) whose access key id is the key
    // from the key file, sent under the `/s3` mount. A key kleis does not know is refused with 401.
    // The low-level signer remains usable independently of endpoint construction.
    async fn signed(
        c: &Client,
        base: &str,
        access: &str,
        method: &str,
        key: &str,
        body: &[u8],
    ) -> (StatusCode, Vec<u8>) {
        let sc = S3Client::from_endpoint(base, "lake-bucket", access, access, "auto", 1).unwrap();
        let (path, headers, _, _) = iotadb::s3_loop::signed_request_with_headers(
            sc.s3(),
            "lake-bucket",
            method,
            key,
            "",
            body,
            &[],
        );
        let url = format!("{base}/s3{path}");
        let mut req = match method {
            "PUT" => c.put(&url).body(body.to_vec()),
            _ => c.get(&url),
        };
        for (k, v) in &headers {
            req = req.header(
                iotadb::http_stack::HeaderName::try_from(k.as_str()).expect("a header name"),
                iotadb::http_stack::header_value(v.as_str()),
            );
        }
        let r = req.send().await.unwrap();
        let st = r.status();
        (st, r.bytes().await.to_vec())
    }
    let (st, _) = signed(&c, &server.base, "tc_not_a_key", "PUT", "obj1", b"hello").await;
    assert_eq!(
        st,
        StatusCode::UNAUTHORIZED,
        "an unknown access key id is refused"
    );
    let (st, _) = signed(&c, &server.base, "test-key", "PUT", "obj1", b"hello").await;
    assert_eq!(
        st,
        StatusCode::UNAUTHORIZED,
        "the old default test-key is no way in"
    );
    let (st, _) = signed(&c, &server.base, &key, "PUT", "obj1", b"hello").await;
    assert!(
        st.is_success(),
        "a PUT signed with the minted key is served, got {st}"
    );
    let (st, got) = signed(&c, &server.base, &key, "GET", "obj1", b"").await;
    assert!(st.is_success(), "GET got {st}");
    assert_eq!(
        got, b"hello",
        "the object written through the authenticated /s3 reads back"
    );

    // Control: SigV4 is for /s3 only; the same access key id as a Bearer-less SigV4 header on /lake is refused.
    let r = c
        .get(&search)
        .header(
            "authorization",
            iotadb::http_stack::header_value(format!("AWS4-HMAC-SHA256 Credential={key}/20261129/auto/s3/aws4_request, SignedHeaders=host, Signature=00").as_str()),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
    let _ = server.http;
    drop(server);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_lake_that_cannot_be_loaded_stops_the_server_and_a_good_one_does_not() {
    let root = scratch("corrupt");
    let kleis = root.join("kleis");
    let lake = root.join("lake");
    std::fs::create_dir_all(&kleis).unwrap();
    mint(&kleis, "svc", &root.join("svc-key"));
    corpus().seal_to(&lake).unwrap();

    // Control: the sealed lake loads (the server keeps running).
    let mut ok = command(&kleis, &lake, [free_port(), free_port(), free_port()])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        ok.try_wait().unwrap().is_none(),
        "a good lake must start the server"
    );
    let _ = ok.kill();
    let _ = ok.wait();

    // A manifests file that is a directory cannot be read: the server must exit non-zero, not start with an empty lake.
    let manifests = lake.join("manifests");
    std::fs::remove_file(&manifests).unwrap();
    std::fs::create_dir(&manifests).unwrap();
    let mut bad = command(&kleis, &lake, [free_port(), free_port(), free_port()])
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let code = loop {
        if let Some(s) = bad.try_wait().unwrap() {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "the server kept running over an unreadable lake"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!code.success(), "must exit non-zero, got {code}");
    let _ = std::fs::remove_dir_all(&root);
}

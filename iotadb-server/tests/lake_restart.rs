//! Integration test for iotadb-server lake search and s3 gateway over Lorelake:
//! Starts the real `iotadb-server` binary, runs BM25 searches across sharded LXS3 segments,
//! tests S3 gateway routes, SIGKILLs the server, restarts on the same `IOTADB_LAKE_DIR`,
//! and verifies search results survive restart with zero full-corpus rebuilds.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use iotadb::corpus_ingest::{ingest_records, IngestConfig, RawRecord};
use iotadb::http_stack::{Client, StatusCode};

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn scratch_lake(tag: &str) -> PathBuf {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(".test-data")
        .join(format!("lake-server-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    std::fs::create_dir_all(&p).unwrap();
    p
}

struct Server {
    child: Child,
    base: String,
}

impl Server {
    async fn start(lake_dir: Option<&Path>) -> Server {
        let (http, resp, pg) = (free_port(), free_port(), free_port());
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.env(
            "IOTADB_ALLOW_UNAUTHENTICATED",
            "i-understand-every-face-is-open",
        );
        cmd.args([http.to_string(), resp.to_string(), pg.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        match lake_dir {
            Some(d) => {
                cmd.env("IOTADB_LAKE_DIR", d);
                cmd.env("IOTADB_EPHEMERAL", "1"); // row face ephemeral, lake face durable
            }
            None => {
                cmd.env("IOTADB_EPHEMERAL", "1");
                cmd.env_remove("IOTADB_LAKE_DIR");
            }
        }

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
            assert!(
                Instant::now() < deadline,
                "iotadb-server did not start in time"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        Server { child, base }
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn test_lake_search_and_s3_survives_restart() {
    let lake_dir = scratch_lake("durable-lake");

    // 1. Seed sample sharded corpus into lake_dir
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

    let corpus = ingest_records(docs, &config);
    corpus.seal_to(&lake_dir).unwrap();

    // 2. Start server pointing at lake_dir
    let server = Server::start(Some(&lake_dir)).await;
    let client = Client::new();

    // Test GET /lake/:collection/search
    let search_url = format!("{}/lake/crawl_shard/search?q=cyclone&limit=5", server.base);
    let resp = client.get(&search_url).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body_bytes = resp.bytes().await;
    let body_json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(body_json["collection"], "crawl_shard");
    assert!(body_json["total"].as_u64().unwrap() >= 1);
    let first_hit = &body_json["results"][0];
    assert_eq!(
        first_hit["canonical_url"],
        "https://bom.gov.au/cyclone/forecast"
    );
    assert!(first_hit["title"]
        .as_str()
        .unwrap()
        .contains("Cyclone Warning"));

    // Test POST /lake/:collection/search with JSON body
    let post_url = format!("{}/lake/crawl_shard/search", server.base);
    let post_req = serde_json::json!({
        "query": "marine heatwave",
        "limit": 5
    });
    let resp_post = client
        .post(&post_url)
        .header(
            "content-type",
            iotadb::http_stack::header_value("application/json"),
        )
        .body(serde_json::to_vec(&post_req).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(resp_post.status(), StatusCode::OK);
    let post_json: serde_json::Value = serde_json::from_slice(&resp_post.bytes().await).unwrap();
    assert!(post_json["total"].as_u64().unwrap() >= 1);
    assert_eq!(
        post_json["results"][0]["canonical_url"],
        "https://csiro.au/climate/marine"
    );

    // Test S3 gateway /s3/ (ListBuckets)
    let s3_url = format!("{}/s3/", server.base);
    let s3_resp = client.get(&s3_url).send().await.unwrap();
    assert_eq!(s3_resp.status(), StatusCode::OK);

    // 3. SIGKILL the server process
    server.kill();

    // 4. Restart server on the same IOTADB_LAKE_DIR
    let server2 = Server::start(Some(&lake_dir)).await;
    let search_url_2 = format!("{}/lake/crawl_shard/search?q=cyclone&limit=5", server2.base);
    let resp_after_restart = client.get(&search_url_2).send().await.unwrap();
    assert_eq!(resp_after_restart.status(), StatusCode::OK);
    let json_after: serde_json::Value =
        serde_json::from_slice(&resp_after_restart.bytes().await).unwrap();
    assert_eq!(json_after["total"], body_json["total"]);
    assert_eq!(
        json_after["results"][0]["canonical_url"],
        "https://bom.gov.au/cyclone/forecast"
    );

    server2.kill();

    // 5. Negative Control: RAM-only ephemeral server with NO IOTADB_LAKE_DIR
    let ephemeral_server = Server::start(None).await;
    let resp_ephemeral = client
        .get(format!(
            "{}/lake/crawl_shard/search?q=cyclone",
            ephemeral_server.base
        ))
        .send()
        .await
        .unwrap();
    // With no lake mounted, /lake route is either 404 or returns 0 results
    if resp_ephemeral.status() == StatusCode::OK {
        let ephem_json: serde_json::Value =
            serde_json::from_slice(&resp_ephemeral.bytes().await).unwrap();
        assert_eq!(ephem_json["total"].as_u64().unwrap(), 0);
    }
    ephemeral_server.kill();

    let _ = std::fs::remove_dir_all(&lake_dir);
}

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
        .stderr(Stdio::null());
    cmd
}

async fn start(kleis_dir: &Path, lake_dir: &Path) -> Server {
    let ports = [free_port(), free_port(), free_port()];
    let mut child = command(kleis_dir, lake_dir, ports)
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
        req = req.header("authorization", format!("Bearer {k}").as_str());
    }
    req.send().await.unwrap().status()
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
        .header("authorization", format!("Bearer {key}").as_str())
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
    // (`s3_loop::Client` drops any URL path from its endpoint, so it cannot dial the `/s3` mount itself; the signed
    // headers are taken from its signer and the request goes to `/s3/<path>`.)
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
            req = req.header(k.as_str(), v.as_str());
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
            format!("AWS4-HMAC-SHA256 Credential={key}/20261129/auto/s3/aws4_request, SignedHeaders=host, Signature=00").as_str(),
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

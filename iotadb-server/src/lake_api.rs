//! Authenticated lake search, bounded peer federation, and atomic disk reload.
//! Authentication is applied to the final router by main, not to this merged router.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iotadb::corpus_ingest::{search_sharded_lake, ShardedSearchResult};
use iotadb::http_stack::{Client, Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::s3_loop::Client as S3Client;
use iotadb::{Lorelake, Versioned};

#[derive(Clone)]
pub struct ClusterConfig {
    pub peers: Vec<String>,
    bearer: Option<String>,
    pub timeout: Duration,
    pub search_only: bool,
}
impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            peers: Vec::new(),
            bearer: None,
            timeout: Duration::from_millis(2500),
            search_only: false,
        }
    }
}
impl ClusterConfig {
    pub fn from_env() -> std::io::Result<Self> {
        let peers: Vec<String> = std::env::var("IOTADB_CLUSTER_PEERS")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_string())
            .collect();
        for peer in &peers {
            if !(peer.starts_with("http://") || peer.starts_with("https://"))
                || peer.contains(['@', '?', '#', '\r', '\n'])
            {
                return Err(std::io::Error::other("invalid cluster peer URL"));
            }
        }
        let bearer = std::env::var_os("IOTADB_PEER_KEY_FILE")
            .map(PathBuf::from)
            .map(|p| iotadb::s3_loop::read_bearer_key_file(&p))
            .transpose()?;
        let timeout = match std::env::var("IOTADB_PEER_TIMEOUT_MS") {
            Ok(v) => Duration::from_millis(
                v.parse::<u64>()
                    .ok()
                    .filter(|v| *v > 0)
                    .ok_or_else(|| std::io::Error::other("invalid IOTADB_PEER_TIMEOUT_MS"))?,
            ),
            Err(_) => Duration::from_millis(2500),
        };
        Ok(Self {
            peers,
            bearer,
            timeout,
            search_only: false,
        })
    }
}

/// Validate under the snapshot writer lock to serialize with durable /s3 writes.
/// Pinned readers keep their old Arc; blocking disk work stays off async executors.
pub async fn reload_lake(lake: &Versioned<Lorelake>, dir: &Path) -> std::io::Result<(usize, u128)> {
    reload_lake_mode(lake, dir, false).await
}
async fn reload_lake_mode(
    lake: &Versioned<Lorelake>,
    dir: &Path,
    search_only: bool,
) -> std::io::Result<(usize, u128)> {
    let start = Instant::now();
    let dir = dir.to_path_buf();
    let lake = lake.clone();
    let runtime = tokio::runtime::Handle::current();
    let refs = tokio::task::spawn_blocking(move || {
        runtime.block_on(lake.try_write(|current| {
            let replacement = if search_only {
                iotadb::corpus_ingest::validate_search_lake_dir(&dir)?
            } else {
                iotadb::corpus_ingest::validate_lake_dir(&dir)?
            };
            let count = replacement.list_refs().len();
            crate::operations::metrics().snapshot(&replacement, Some(&dir));
            *current = replacement;
            crate::operations::metrics().reloaded();
            Ok::<_, std::io::Error>(count)
        }))
    })
    .await
    .map_err(std::io::Error::other)??;
    Ok((refs, start.elapsed().as_millis()))
}

/// Compare refs bytes, not timestamps (batches may share the same mtime).
pub fn watch_lake(lake: Versioned<Lorelake>, dir: PathBuf, seconds: u64, search_only: bool) {
    if seconds == 0 {
        return;
    }
    tokio::spawn(async move {
        let mut previous = std::fs::read(dir.join("refs")).ok();
        loop {
            tokio::time::sleep(Duration::from_secs(seconds)).await;
            let current = std::fs::read(dir.join("refs")).ok();
            if current != previous {
                match reload_lake_mode(&lake, &dir, search_only).await {
                    Ok(_) => previous = current,
                    Err(e) => eprintln!("iotadb lake watcher: reload refused: {e}"),
                }
            }
        }
    });
}

#[derive(serde::Deserialize)]
struct SearchRequestBody {
    query: Option<String>,
    q: Option<String>,
    limit: Option<usize>,
    k: Option<usize>,
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn json_response(status: StatusCode, body: &impl serde::Serialize) -> Response {
    Response::new(
        status,
        serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec()),
    )
    .with_header("content-type", "application/json")
}

fn merge_hits(mut hits: Vec<ShardedSearchResult>, limit: usize) -> Vec<ShardedSearchResult> {
    hits.retain(|hit| hit.score.is_finite());
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.canonical_url.cmp(&b.canonical_url))
    });
    let mut seen = std::collections::HashSet::new();
    hits.retain(|hit| seen.insert(hit.canonical_url.clone()));
    hits.truncate(limit);
    hits
}

async fn handle_search(
    lake: Versioned<Lorelake>,
    s3_client: Option<Arc<S3Client>>,
    config: ClusterConfig,
    req: Request,
) -> Response {
    let collection = req
        .extensions()
        .get::<PathParams>()
        .and_then(|p| p.get("collection").map(str::to_string))
        .unwrap_or_else(|| "crawl_shard".to_string());
    let (query, limit) = if req.method() == Method::POST {
        match serde_json::from_slice::<SearchRequestBody>(req.body()) {
            Ok(body) => (
                body.query.or(body.q).unwrap_or_default(),
                body.limit.or(body.k).unwrap_or(10),
            ),
            Err(_) => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({"error": "invalid JSON search body"}),
                )
            }
        }
    } else {
        let pairs: Vec<_> = req
            .uri()
            .path_and_query()
            .split_once('?')
            .map(|(_, q)| q)
            .unwrap_or("")
            .split('&')
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (percent_decode(k), percent_decode(v))
            })
            .collect();
        let query = pairs
            .iter()
            .find(|(k, _)| k == "q" || k == "query")
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let limit = pairs
            .iter()
            .find(|(k, _)| k == "k" || k == "limit")
            .and_then(|(_, v)| v.parse().ok())
            .unwrap_or(10);
        (query, limit)
    };
    if query.trim().is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({"error": "missing query parameter 'q' or 'query'"}),
        );
    }
    // Bound peer response size/work to the same API limit as the local search.
    let limit = limit.min(10_000);
    let mut tasks = tokio::task::JoinSet::new();
    // Any hop marker suppresses fan-out, including malformed markers: fail safe against cycles.
    if req.headers().get("x-iotadb-hop").is_none() {
        for (index, peer) in config.peers.iter().enumerate() {
            let path = req
                .uri()
                .path_and_query()
                .split('?')
                .next()
                .unwrap_or("/lake/search");
            let url = format!("{peer}{path}");
            let body = serde_json::json!({"query": query, "limit": limit}).to_string();
            let bearer = config.bearer.clone();
            let timeout = config.timeout;
            tasks.spawn(async move {
                let request = async move {
                    let client = Client::builder().redirect(false).build();
                    let mut request = client
                        .post(&url)
                        .header("content-type", "application/json")
                        .header("x-iotadb-hop", "1")
                        .body(body);
                    if let Some(token) = bearer {
                        request = request.header("authorization", format!("Bearer {token}"));
                    }
                    let response = request.send().await.map_err(|_| "transport error")?;
                    if !response.status().is_success() {
                        return Err("HTTP error");
                    }
                    let value: serde_json::Value = serde_json::from_slice(&response.bytes().await)
                        .map_err(|_| "invalid JSON")?;
                    serde_json::from_value::<Vec<ShardedSearchResult>>(value["results"].clone())
                        .map_err(|_| "invalid results")
                };
                (
                    index,
                    tokio::time::timeout(timeout, request)
                        .await
                        .unwrap_or(Err("timeout")),
                )
            });
        }
    }
    let peers_queried = tasks.len();
    let snapshot = lake.pin().await;
    let local = tokio::task::spawn_blocking({
        let collection = collection.clone();
        let query = query.clone();
        move || search_sharded_lake(&snapshot, &collection, &query, limit, s3_client.as_deref())
    })
    .await;
    let mut warnings = Vec::new();
    let mut local_failed = false;
    let mut hits = match local {
        Ok(Ok(hits)) => hits,
        _ => {
            local_failed = true;
            warnings.push("local shard search failed".to_string());
            Vec::new()
        }
    };
    let mut peers_responded = 0;
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((_, Ok(peer_hits))) => {
                peers_responded += 1;
                hits.extend(peer_hits);
            }
            Ok((index, Err(reason))) => warnings.push(format!("peer {index}: {reason}")),
            Err(_) => warnings.push("peer task failed".into()),
        }
    }
    let results = merge_hits(hits, limit);
    json_response(
        if local_failed && peers_responded == 0 {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::OK
        },
        &serde_json::json!({"collection": collection, "query": query, "total": results.len(), "results": results,
            "peers_queried": peers_queried, "peers_responded": peers_responded, "warnings": warnings}),
    )
}

pub fn lake_search_router(lake: Versioned<Lorelake>, s3_client: Option<Arc<S3Client>>) -> Router {
    configured_router(lake, s3_client, ClusterConfig::default(), None)
}

pub fn configured_router(
    lake: Versioned<Lorelake>,
    s3_client: Option<Arc<S3Client>>,
    config: ClusterConfig,
    dir: Option<PathBuf>,
) -> Router {
    let mut router = Router::new();
    for path in ["/lake/:collection/search", "/lake/search"] {
        for method in [Method::GET, Method::POST] {
            let (l, c, cluster) = (lake.clone(), s3_client.clone(), config.clone());
            router = router.route(method, path, move |req| {
                let (l, c, cluster) = (l.clone(), c.clone(), cluster.clone());
                async move { handle_search(l, c, cluster, req).await }
            });
        }
    }
    let search_only = config.search_only;
    router.route(Method::POST, "/lake/reload", move |_| {
        let l = lake.clone();
        let dir = dir.clone();
        async move {
            match dir {
                Some(dir) => match reload_lake_mode(&l, &dir, search_only).await {
                    Ok((refs_count, reload_ms)) => json_response(
                        StatusCode::OK,
                        &serde_json::json!({"refs_count": refs_count, "reload_ms": reload_ms}),
                    ),
                    Err(_) => json_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        &serde_json::json!({"error": "reload refused; previous snapshot retained"}),
                    ),
                },
                None => json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({"error": "IOTADB_LAKE_DIR is not configured"}),
                ),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn hit(url: &str, score: f32) -> ShardedSearchResult {
        ShardedSearchResult {
            canonical_url: url.into(),
            score,
            doc_id: 0,
            title: String::new(),
            excerpt: String::new(),
            content_sha256: String::new(),
            warc_record_id: String::new(),
            warc_date: String::new(),
            shard: String::new(),
        }
    }
    #[test]
    fn merge_deduplicates_highest_score_then_limits() {
        let hits = merge_hits(
            vec![
                hit("a", 1.0),
                hit("b", 2.0),
                hit("a", 3.0),
                hit("nan", f32::NAN),
            ],
            2,
        );
        assert_eq!(
            hits.iter()
                .map(|h| (h.canonical_url.as_str(), h.score))
                .collect::<Vec<_>>(),
            vec![("a", 3.0), ("b", 2.0)]
        );
        assert!(merge_hits(vec![hit("a", 1.0)], 0).is_empty());
    }
    #[tokio::test]
    async fn peer_timeout_and_http_error_are_nonfatal_and_authenticated() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let router = Router::new()
            .route(
                Method::POST,
                "/slow/lake/search",
                |req: Request| async move {
                    assert!(req.headers().get("authorization").is_some());
                    assert!(req.headers().get("x-iotadb-hop").is_some());
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    json_response(StatusCode::OK, &serde_json::json!({"results": []}))
                },
            )
            .route(Method::POST, "/error/lake/search", |_| async {
                json_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    &serde_json::json!({"error": "fixture"}),
                )
            });
        let server = tokio::spawn(iotadb::http_stack::serve(("127.0.0.1", port), router));
        tokio::time::sleep(Duration::from_millis(30)).await;
        let config = ClusterConfig {
            peers: vec![
                format!("http://127.0.0.1:{port}/slow"),
                format!("http://127.0.0.1:{port}/error"),
            ],
            bearer: Some("test-only-token".into()),
            timeout: Duration::from_millis(50),
            search_only: false,
        };
        let response = handle_search(
            Versioned::new(Lorelake::new(64, 256, 1024)),
            None,
            config,
            Request::new(Method::GET, "/lake/search?q=cyclone".parse().unwrap()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let value: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(value["peers_queried"], 2);
        assert_eq!(value["peers_responded"], 0);
        assert_eq!(value["warnings"].as_array().unwrap().len(), 2);
        assert!(value["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap().contains("timeout")));
        server.abort();
    }

    #[tokio::test]
    async fn reload_retains_pinned_readers_and_refuses_missing_chunks() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../.test-data")
            .join(format!("reload-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut initial = Lorelake::new(64, 256, 1024);
        initial.commit("old", b"old snapshot");
        iotadb::seal_to_dir(&initial, &dir).unwrap();
        let shared = Versioned::new(initial);
        let pinned = shared.pin().await;
        let mut changed = (*pinned).clone();
        changed.commit("new", b"new snapshot");
        iotadb::seal_to_dir(&changed, &dir).unwrap();
        let (count, _) = reload_lake(&shared, &dir).await.unwrap();
        assert!(count >= 2);
        assert!(pinned.resolve_ref("new").is_none());
        assert!(shared.pin().await.resolve_ref("new").is_some());
        let old_refs = shared.pin().await.list_refs();
        let head = changed.resolve_ref("new").unwrap();
        let hash = &changed.get_version(&head).unwrap().chunk_hashes[0];
        let chunk = dir.join("chunks").join(&hash[..2]).join(&hash[2..]);
        let backup = chunk.with_extension("backup");
        std::fs::rename(&chunk, &backup).unwrap();
        assert!(reload_lake(&shared, &dir).await.is_err());
        assert_eq!(shared.pin().await.list_refs(), old_refs);
        std::fs::rename(backup, chunk).unwrap();
        std::fs::write(dir.join("refs"), "broken\tmissing\n").unwrap();
        assert!(reload_lake(&shared, &dir).await.is_err());
        assert_eq!(shared.pin().await.list_refs(), old_refs);
        std::fs::write(dir.join("refs"), "malformed-no-tab\n").unwrap();
        assert!(reload_lake_mode(&shared, &dir, true).await.is_err());
        assert_eq!(shared.pin().await.list_refs(), old_refs);
        // The test owns this directory; no foreign target or cache is removed.
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap();
            } else {
                std::fs::remove_file(path).unwrap();
            }
        }
        std::fs::remove_dir(dir).unwrap();
    }
}

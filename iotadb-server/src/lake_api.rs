//! Authenticated lake search, bounded peer federation, and atomic disk reload.
//! Authentication is applied to the final router by main, not to this merged router.
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use iotadb::corpus_ingest::{
    search_sharded_lake_filtered_measured, search_sharded_lake_measured, SearchMemoryStats,
    ShardedSearchResult,
};
use iotadb::http_stack::{Client, Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::s3_loop::Client as S3Client;
use iotadb::{Lorelake, Versioned};

#[derive(Clone)]
pub struct ClusterConfig {
    pub peers: Vec<String>,
    pub(crate) bearer: Option<String>,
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
        if peers.len() > 16 {
            return Err(std::io::Error::other(
                "at most 16 cluster peers are supported",
            ));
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
    watch_lake_catalog(lake, dir, seconds, search_only, None)
}
pub fn watch_lake_catalog(
    lake: Versioned<Lorelake>,
    dir: PathBuf,
    seconds: u64,
    search_only: bool,
    explorer: Option<crate::corpus_explorer::Explorer>,
) {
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
                    Ok(_) => {
                        previous = current;
                        if let Some(e) = &explorer {
                            if let Err(error) = e.warm().await {
                                eprintln!("iotadb catalog refresh refused: {error}");
                            }
                        }
                    }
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
    domain: Option<String>,
    tld: Option<String>,
    host: Option<String>,
    path_prefix: Option<String>,
}

pub(crate) fn percent_decode(value: &str) -> String {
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
    .with_header(
        "content-type",
        iotadb::http_stack::header_value("application/json"),
    )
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
    let filters = if req.method() == Method::POST {
        serde_json::from_slice::<SearchRequestBody>(req.body())
            .map(|b| {
                (
                    b.domain,
                    b.tld.map(|t| crate::corpus_explorer::normalize_tld(&t)),
                    b.host,
                    b.path_prefix,
                )
            })
            .unwrap_or_default()
    } else {
        let p = crate::corpus_explorer::params(&req);
        (
            p.get("domain").cloned(),
            p.get("tld")
                .map(|t| crate::corpus_explorer::normalize_tld(t)),
            p.get("host").cloned(),
            p.get("path_prefix").cloned(),
        )
    };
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
    if req.headers().get("x-iotadb-hop").is_none()
        && req.headers().get("x-iotadb-internal-hop").is_none()
    {
        for (index, peer) in config.peers.iter().enumerate() {
            let path = req
                .uri()
                .path_and_query()
                .split('?')
                .next()
                .unwrap_or("/lake/search");
            let url = format!("{peer}{path}");
            let body = serde_json::json!({"query": query, "limit": limit, "domain":filters.0, "tld":filters.1, "host":filters.2, "path_prefix":filters.3}).to_string();
            let bearer = config.bearer.clone();
            let timeout = config.timeout;
            tasks.spawn(async move {
                let request = async move {
                    let client = Client::builder().redirect(false).build();
                    let mut request = client
                        .post(&url)
                        .header(
                            "content-type",
                            iotadb::http_stack::header_value("application/json"),
                        )
                        .header("x-iotadb-hop", iotadb::http_stack::header_value("1"))
                        .header(
                            "x-iotadb-internal-hop",
                            iotadb::http_stack::header_value("1"),
                        )
                        .body(body);
                    if let Some(token) = bearer {
                        request = request.header(
                            "authorization",
                            iotadb::http_stack::header_value(format!("Bearer {token}")),
                        );
                    }
                    let response = request.send().await.map_err(|_| "transport error")?;
                    if !response.status().is_success() {
                        return Err("HTTP error");
                    }
                    let value: serde_json::Value = serde_json::from_slice(&response.bytes().await)
                        .map_err(|_| "invalid JSON")?;
                    let hits = serde_json::from_value::<Vec<ShardedSearchResult>>(
                        value["results"].clone(),
                    )
                    .map_err(|_| "invalid results")?;
                    // A peer that fell back to the walk says so; the merged response must carry
                    // that, or a slow-but-correct peer is invisible behind this one's numbers.
                    let fallback = value["fallback_reason"].as_str().map(str::to_string);
                    Ok((hits, fallback))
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
        let filters = filters.clone();
        move || {
            let mut memory = SearchMemoryStats::default();
            let searched = if filters.0.is_none()
                && filters.1.is_none()
                && filters.2.is_none()
                && filters.3.is_none()
            {
                search_sharded_lake_measured(
                    &snapshot,
                    &collection,
                    &query,
                    limit,
                    s3_client.as_deref(),
                    &mut memory,
                )
            } else {
                search_sharded_lake_filtered_measured(
                    &snapshot,
                    &collection,
                    &query,
                    limit,
                    s3_client.as_deref(),
                    &mut memory,
                    Some(&|r| {
                        crate::corpus_explorer::address(&r.canonical_url).is_some_and(|a| {
                            filters.0.as_ref().is_none_or(|d| d == &a.1)
                                && filters.1.as_ref().is_none_or(|t| t == &a.2)
                                && filters.2.as_ref().is_none_or(|h| h == &a.0)
                                && filters.3.as_ref().is_none_or(|p| a.3.starts_with(p))
                        })
                    }),
                )
            };
            (searched, memory)
        }
    })
    .await;
    let mut warnings = Vec::new();
    let mut local_failed = false;
    let (local, memory) = match local {
        Ok((searched, memory)) => (searched, memory),
        Err(_) => (
            Err(std::io::Error::other("search task failed")),
            SearchMemoryStats::default(),
        ),
    };
    let mut hits = match local {
        Ok(hits) => hits,
        _ => {
            local_failed = true;
            warnings.push("local shard search failed".to_string());
            Vec::new()
        }
    };
    let mut peers_responded = 0;
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((index, Ok((peer_hits, peer_fallback)))) => {
                peers_responded += 1;
                if let Some(reason) = peer_fallback {
                    warnings.push(format!("peer {index}: scan fallback ({reason})"));
                }
                hits.extend(peer_hits);
            }
            Ok((index, Err(reason))) => warnings.push(format!("peer {index}: {reason}")),
            Err(_) => warnings.push("peer task failed".into()),
        }
    }
    if filters.0.is_some() || filters.1.is_some() {
        hits.retain(|h| {
            crate::corpus_explorer::address(&h.canonical_url).is_some_and(|a| {
                filters.0.as_ref().is_none_or(|d| &a.1 == d)
                    && filters.1.as_ref().is_none_or(|t| &a.2 == t)
            })
        });
    }
    let results = merge_hits(hits, limit);
    // A scan fallback is correct but slow; it is never silent. The decision the lib made is
    // carried to the operator (log) and the caller (response) verbatim.
    if let Some(reason) = memory.fallback_reason {
        eprintln!(
            "iotadb lake search: scan fallback ({reason}) on collection {collection} (query {} chars)",
            query.len()
        );
    }
    if let Some(reason) = memory.pack_fallback_reason {
        eprintln!(
            "iotadb lake search: posting-pack fallback ({reason}) on collection {collection} (query {} chars)",
            query.len()
        );
    }
    if let Some(reason) = memory.doc_index_fallback_reason {
        eprintln!(
            "iotadb lake search: doc-index fallback ({reason}) on collection {collection} (query {} chars)",
            query.len()
        );
    }
    let search_path = if local_failed {
        "failed"
    } else if memory.pack {
        "posting-pack"
    } else if memory.addressed {
        "term-directory"
    } else {
        "scan"
    };
    json_response(
        if local_failed && peers_responded == 0 {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::OK
        },
        &serde_json::json!({"collection": collection, "query": query, "total": results.len(), "results": results,
            "search_path": search_path, "fallback_reason": memory.fallback_reason,
            "pack_fallback_reason": memory.pack_fallback_reason,
            "pack_chunk_reads": memory.pack_chunk_reads, "pack_range_reads": memory.pack_range_reads,
            "pack_bytes_read": memory.pack_bytes_read,
            "doc_index": memory.doc_index, "doc_index_chunk_reads": memory.doc_index_chunk_reads,
            "doc_index_range_reads": memory.doc_index_range_reads, "doc_index_bytes_read": memory.doc_index_bytes_read,
            "doc_index_fallback_reason": memory.doc_index_fallback_reason,
            "scoring_micros": memory.scoring_micros, "metadata_micros": memory.metadata_micros,
            "segment_reads": memory.segment_reads, "segment_bytes_read": memory.segment_bytes_read,
            "directory_chunk_reads": memory.directory_chunk_reads, "directory_bytes_read": memory.directory_bytes_read,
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
    configured_router_catalog(lake, s3_client, config, dir, None)
}
pub fn configured_router_catalog(
    lake: Versioned<Lorelake>,
    s3_client: Option<Arc<S3Client>>,
    config: ClusterConfig,
    dir: Option<PathBuf>,
    explorer: Option<crate::corpus_explorer::Explorer>,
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
        let explorer=explorer.clone();
        async move {
            match dir {
                Some(dir) => match reload_lake_mode(&l, &dir, search_only).await {
                    Ok((refs_count, reload_ms)) => {
                        let catalog_error=if let Some(e)=explorer {e.warm().await.err()}else{None};
                        json_response(StatusCode::OK,&serde_json::json!({"refs_count":refs_count,"reload_ms":reload_ms,"catalog_error":catalog_error}))
                    },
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

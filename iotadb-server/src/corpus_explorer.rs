//! Bounded metadata-only corpus browsing. No corpus body is read or retained.
use crate::lake_api::ClusterConfig;
use iotadb::corpus_ingest::{decode_metadata_tsv, DocMetadataRecord};
use iotadb::http_stack::{Client, Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::{Lorelake, Versioned};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

pub const MAX_LIMIT: usize = 2000;
const MAX_WINDOW: usize = 10_000;
const MAX_DOMAINS: usize = 2_000_000;
const MAX_HOSTS: usize = 4_000_000;
#[derive(Clone, Copy)]
struct CatalogLimits {
    domains: usize,
    hosts: usize,
}
impl CatalogLimits {
    fn from_env() -> Self {
        fn limit(name: &str, default: usize) -> usize {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|v| *v > 0)
                .unwrap_or(default)
        }
        Self {
            domains: limit("IOTADB_CATALOG_MAX_DOMAINS", MAX_DOMAINS),
            hosts: limit("IOTADB_CATALOG_MAX_HOSTS", MAX_HOSTS),
        }
    }
}
const MAX_ROW: usize = 1024 * 1024;
type Result<T> = std::result::Result<T, String>;

pub fn json(status: StatusCode, value: &impl Serialize) -> Response {
    Response::new(status, serde_json::to_vec(value).unwrap_or_default()).with_header(
        "content-type",
        iotadb::http_stack::header_value("application/json"),
    )
}
pub fn error(message: impl ToString) -> Response {
    json(
        StatusCode::BAD_REQUEST,
        &serde_json::json!({"error":message.to_string()}),
    )
}
pub fn params(req: &Request) -> BTreeMap<String, String> {
    req.uri()
        .path_and_query()
        .split_once('?')
        .map(|(_, q)| q)
        .unwrap_or("")
        .split('&')
        .filter_map(|p| p.split_once('='))
        .map(|(k, v)| {
            (
                crate::lake_api::percent_decode(k),
                crate::lake_api::percent_decode(v),
            )
        })
        .collect()
}
pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn clipped(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}
fn sample_text(s: &str, n: usize) -> String {
    let mut value = s.to_string();
    iotadb::corpus_ingest::truncate_to_char_boundary(&mut value, n);
    value
}

/// Australian public suffixes, including state namespaces and state education/government.
pub fn address(url: &str) -> Option<(String, String, String, String)> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    let host = authority
        .split(':')
        .next()?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.len() > 253 || host.is_empty() {
        return None;
    }
    let labels: Vec<_> = host.split('.').collect();
    let n = labels.len();
    let states = ["act", "nsw", "nt", "qld", "sa", "tas", "vic", "wa"];
    let mut suffix = 1;
    if n >= 2 && labels[n - 1] == "au" {
        let second = labels[n - 2];
        if [
            "com", "org", "net", "edu", "gov", "asn", "id", "csiro", "oz", "conf", "info",
        ]
        .contains(&second)
            || states.contains(&second)
        {
            suffix = 2;
        }
        // csiro.au is directly registered, not a public namespace.
        if second == "csiro" {
            suffix = 1;
        }
        if n >= 3 && ["gov", "edu"].contains(&second) && states.contains(&labels[n - 3]) {
            suffix = 3;
        }
    }
    let domain = labels[n.saturating_sub(suffix + 1)..].join(".");
    let tld = format!(".{}", labels[n.saturating_sub(suffix)..].join("."));
    let tail = &rest[rest.find(['/', '?', '#']).unwrap_or(rest.len())..];
    let path = if tail.starts_with('/') {
        tail.split(['?', '#']).next().unwrap_or("/")
    } else {
        "/"
    };
    Some((host, domain, tld, clipped(path, 4096)))
}
/// The caller form of a `tld` filter, normalized to the catalog's stored form (dot-prefixed,
/// lowercase: `.gov.au`). Callers send both `gov.au` and `.gov.au`; the catalog always stores
/// the dot-prefixed form (`address` builds it that way), so an exact compare returned zero rows
/// for every dotless query — a tld the catalog demonstrably holds. Idempotent.
#[must_use]
pub fn normalize_tld(t: &str) -> String {
    let core = t.trim().trim_start_matches('.').to_ascii_lowercase();
    if core.is_empty() {
        return String::new();
    }
    format!(".{core}")
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Slice {
    pub query: Option<String>,
    pub domain: Option<String>,
    pub tld: Option<String>,
    pub host: Option<String>,
    pub path_prefix: Option<String>,
    pub limit: Option<usize>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Page {
    pub url: String,
    pub host: String,
    pub domain: String,
    pub path: String,
    pub title: String,
    pub excerpt: String,
    pub content_hash: String,
    pub captured_at: String,
    pub shard: String,
}
impl Page {
    fn from_record(r: DocMetadataRecord, shard: &str) -> Option<Self> {
        let (host, domain, _, path) = address(&r.canonical_url)?;
        Some(Self {
            url: clipped(&r.canonical_url, 4096),
            host,
            domain,
            path,
            title: clipped(&r.title, 512),
            excerpt: clipped(&r.excerpt, 1024),
            content_hash: r.content_sha256,
            captured_at: r.warc_date,
            shard: shard.into(),
        })
    }
    fn matches(&self, s: &Slice) -> bool {
        s.domain.as_ref().is_none_or(|d| d == &self.domain)
            && s.host.as_ref().is_none_or(|h| h == &self.host)
            && s.tld
                .as_ref()
                .is_none_or(|t| address(&self.url).is_some_and(|a| a.2 == normalize_tld(t)))
            && s.path_prefix
                .as_ref()
                .is_none_or(|p| self.path.starts_with(p))
            && s.query.as_ref().is_none_or(|q| {
                format!("{} {} {}", self.url, self.title, self.excerpt)
                    .to_lowercase()
                    .contains(&q.to_lowercase())
            })
    }
}
/// One chunk plus one bounded TSV record. Walk only reachable lexical shard metadata.
fn scan(
    lake: &Lorelake,
    collection: &str,
    mut f: impl FnMut(Page) -> Result<()>,
) -> Result<(usize, usize, u64)> {
    let mut shards = 0;
    let mut manifests = 0;
    let mut index_bytes = 0;
    for name in lake
        .list_refs()
        .into_iter()
        .filter(|r| r.starts_with(collection))
    {
        shards += 1;
        let mut next = lake.resolve_ref(&name);
        let mut seen = BTreeSet::new();
        while let Some(hash) = next {
            if !seen.insert(hash.clone()) {
                return Err("cyclic shard history".into());
            }
            let v = lake.get_version(&hash).ok_or("missing shard version")?;
            manifests += 1;
            index_bytes += v.toc.iter().map(|s| s.len as u64).sum::<u64>();
            let mut line = Vec::new();
            for hash in &v.chunk_hashes {
                let mut bytes = Vec::new();
                if !lake.read_chunk_into(hash, &mut bytes) {
                    return Err("missing metadata chunk".into());
                }
                for part in bytes.split_inclusive(|b| *b == b'\n') {
                    if line.len().saturating_add(part.len()) > MAX_ROW {
                        return Err("metadata row exceeds 1 MiB".into());
                    }
                    line.extend_from_slice(part);
                    if part.last() == Some(&b'\n') {
                        for r in decode_metadata_tsv(&line) {
                            if let Some(p) = Page::from_record(r, &name) {
                                f(p)?;
                            }
                        }
                        line.clear();
                    }
                }
            }
            for r in decode_metadata_tsv(&line) {
                if let Some(p) = Page::from_record(r, &name) {
                    f(p)?;
                }
            }
            next = v.parents.first().cloned();
        }
    }
    Ok((shards, manifests, index_bytes))
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Domain {
    domain: String,
    tld: String,
    page_count: u64,
    hosts: BTreeSet<u64>,
    sample_hosts: Vec<String>,
    sample_titles: Vec<String>,
    sample_urls: Vec<String>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Catalog {
    domains: BTreeMap<String, Domain>,
    total_docs: u64,
    shards: usize,
    manifest_lines: usize,
    index_bytes: u64,
    catalog_built_at: u64,
}
fn sample(values: &mut Vec<String>, value: String) {
    if values.len() < 3 && !values.contains(&value) {
        values.push(value);
    }
}
impl Catalog {
    fn build(l: &Lorelake, collection: &str, limits: CatalogLimits) -> Result<Self> {
        let mut c = Self::default();
        let mut host_count = 0usize;
        let (shards, manifests, bytes) = scan(l, collection, |p| {
            if !c.domains.contains_key(&p.domain) && c.domains.len() >= limits.domains {
                return Err("catalog domain capacity exceeded".into());
            }
            let d = c.domains.entry(p.domain.clone()).or_insert_with(|| Domain {
                domain: p.domain.clone(),
                tld: address(&p.url).unwrap().2,
                ..Domain::default()
            });
            d.page_count += 1;
            let hash = wirefold::crypto::blake3(p.host.as_bytes());
            if d.hosts
                .insert(u64::from_le_bytes(hash[..8].try_into().unwrap()))
            {
                host_count += 1;
            }
            if host_count > limits.hosts {
                return Err("catalog host capacity exceeded".into());
            }
            sample(&mut d.sample_hosts, p.host);
            sample(&mut d.sample_titles, sample_text(&p.title, 96));
            sample(&mut d.sample_urls, sample_text(&p.url, 256));
            c.total_docs += 1;
            Ok(())
        })?;
        c.shards = shards;
        c.manifest_lines = manifests;
        c.index_bytes = bytes;
        c.catalog_built_at = now();
        Ok(c)
    }
    fn merge(&mut self, other: Self, limits: CatalogLimits) -> Result<()> {
        self.total_docs += other.total_docs;
        self.shards += other.shards;
        self.manifest_lines += other.manifest_lines;
        self.index_bytes += other.index_bytes;
        self.catalog_built_at = self.catalog_built_at.min(other.catalog_built_at);
        for (k, d) in other.domains {
            let entry = self.domains.entry(k).or_insert_with(|| Domain {
                domain: d.domain.clone(),
                tld: d.tld.clone(),
                ..Domain::default()
            });
            entry.page_count += d.page_count;
            entry.hosts.extend(d.hosts);
            for h in d.sample_hosts {
                sample(&mut entry.sample_hosts, h);
            }
            for t in d.sample_titles {
                sample(&mut entry.sample_titles, t);
            }
            for u in d.sample_urls {
                sample(&mut entry.sample_urls, u);
            }
        }
        if self.domains.len() > limits.domains
            || self.domains.values().map(|d| d.hosts.len()).sum::<usize>() > limits.hosts
        {
            return Err("federated catalog capacity exceeded".into());
        }
        Ok(())
    }
}
#[derive(Default)]
struct CatalogEntry {
    refs: Vec<(String, String)>,
    snapshot: Option<Arc<Catalog>>,
    building: bool,
    failure: Option<String>,
    pending: Option<PendingBuild>,
}
type CatalogCache = BTreeMap<String, CatalogEntry>;
/// A build in flight: the refs it was requested for and the lake it reads.
type PendingBuild = (Vec<(String, String)>, Arc<Lorelake>);
struct CatalogUnavailable {
    status: &'static str,
    message: String,
}
impl CatalogUnavailable {
    fn response(self) -> Response {
        json(StatusCode::SERVICE_UNAVAILABLE,&serde_json::json!({"status":self.status,"message":self.message,"retry_after_seconds":2})).with_header("retry-after",iotadb::http_stack::header_value("2"))
    }
}
#[derive(Clone)]
pub struct Explorer {
    pub lake: Versioned<Lorelake>,
    config: ClusterConfig,
    cache: Arc<Mutex<CatalogCache>>,
    limits: CatalogLimits,
    build_slots: Arc<tokio::sync::Semaphore>,
    catalog_requests: Arc<tokio::sync::Semaphore>,
}
impl Explorer {
    pub fn new(lake: Versioned<Lorelake>, config: ClusterConfig) -> Self {
        Self {
            lake,
            config,
            cache: Arc::new(Mutex::new(BTreeMap::new())),
            limits: CatalogLimits::from_env(),
            build_slots: Arc::new(tokio::sync::Semaphore::new(1)),
            catalog_requests: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }
    /// Schedule work only: no metadata IO or catalog lock is held by the caller.
    pub async fn warm(&self) -> Result<()> {
        self.schedule("crawl_shard", true).await
    }
    async fn schedule(&self, collection: &str, force: bool) -> Result<()> {
        let lake = self.lake.pin().await;
        let refs: Vec<_> = lake
            .list_refs()
            .into_iter()
            .filter(|r| r.starts_with(collection))
            .filter_map(|r| lake.resolve_ref(&r).map(|h| (r, h)))
            .collect();
        {
            let mut cache = self.cache.lock().map_err(|_| "catalog lock poisoned")?;
            if !cache.contains_key(collection) && cache.len() >= 4 {
                return Err("catalog collection cache capacity exceeded".into());
            }
            let entry = cache.entry(collection.to_string()).or_default();
            if entry.building {
                // Coalesce reloads arriving during a scan; the worker must build the latest
                // pinned snapshot without needing a subsequent HTTP request to wake it.
                entry.pending = if entry.refs != refs {
                    Some((refs, lake))
                } else {
                    None
                };
                return Ok(());
            }
            if !force && entry.refs == refs && (entry.snapshot.is_some() || entry.failure.is_some())
            {
                return Ok(());
            }
            entry.refs = refs;
            entry.building = true;
            entry.failure = None;
        }
        let collection = collection.to_string();
        let cache = self.cache.clone();
        let limits = self.limits;
        let slots = self.build_slots.clone();
        tokio::spawn(async move {
            let mut lake = lake;
            loop {
                let permit = slots.clone().acquire_owned().await;
                let name = collection.clone();
                let result =
                    tokio::task::spawn_blocking(move || Catalog::build(&lake, &name, limits))
                        .await
                        .unwrap_or_else(|_| Err("catalog worker failed".into()));
                drop(permit);
                let next = {
                    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(entry) = cache.get_mut(&collection) else {
                        break;
                    };
                    match result {
                        Ok(c) => {
                            entry.snapshot = Some(Arc::new(c));
                            entry.failure = None;
                        }
                        Err(error) => {
                            eprintln!("iotadb catalog {collection}: {error}; search and other APIs remain available");
                            entry.failure = Some(error);
                        }
                    }
                    if let Some((refs, next)) = entry.pending.take() {
                        entry.refs = refs;
                        entry.failure = None;
                        Some(next)
                    } else {
                        entry.building = false;
                        None
                    }
                };
                match next {
                    Some(next) => lake = next,
                    None => break,
                }
            }
        });
        Ok(())
    }
    async fn catalog(
        &self,
        collection: &str,
    ) -> std::result::Result<Arc<Catalog>, CatalogUnavailable> {
        self.schedule(collection, false)
            .await
            .map_err(|message| CatalogUnavailable {
                status: "capacity_exceeded",
                message,
            })?;
        let cache = self.cache.lock().map_err(|_| CatalogUnavailable {
            status: "failed",
            message: "catalog lock poisoned".into(),
        })?;
        let entry = &cache[collection];
        if let Some(message) = &entry.failure {
            return Err(CatalogUnavailable {
                status: if message.contains("capacity") {
                    "capacity_exceeded"
                } else {
                    "failed"
                },
                message: message.clone(),
            });
        }
        entry.snapshot.clone().ok_or_else(|| CatalogUnavailable {
            status: "warming",
            message: "initial catalog build is in progress; search and other APIs remain available"
                .into(),
        })
    }
    async fn peer(&self, peer: &str, path: &str) -> Result<serde_json::Value> {
        let client = Client::builder().redirect(false).build();
        let mut req = client.get(format!("{peer}{path}")).header(
            "x-iotadb-internal-hop",
            iotadb::http_stack::header_value("1"),
        );
        if let Some(token) = &self.config.bearer {
            req = req.header(
                "authorization",
                iotadb::http_stack::header_value(format!("Bearer {token}")),
            );
        }
        tokio::time::timeout(self.config.timeout, async {
            let response = req.send().await.map_err(|_| "peer transport failure")?;
            let status = response.status();
            let value: serde_json::Value = serde_json::from_slice(&response.bytes().await)
                .map_err(|_| "invalid peer response")?;
            if !status.is_success() {
                return Err(format!(
                    "peer HTTP failure: {}",
                    value["status"].as_str().unwrap_or("failed")
                ));
            }
            Ok(value)
        })
        .await
        .map_err(|_| "peer timeout")?
    }
    pub async fn pages(
        &self,
        s: Slice,
        offset: usize,
        limit: usize,
        fanout: bool,
    ) -> Result<serde_json::Value> {
        if limit > MAX_LIMIT || offset.saturating_add(limit) > MAX_WINDOW {
            return Err("page window exceeds bounds".into());
        }
        let snapshot = self.lake.pin().await;
        let filter = s.clone();
        let window = offset + limit;
        let (mut total, mut prefixes, mut items) = tokio::task::spawn_blocking(move || {
            let mut total = 0usize;
            let mut prefixes = BTreeMap::<String, u64>::new();
            let mut items = Vec::new();
            scan(&snapshot, "crawl_shard", |p| {
                if !p.matches(&filter) {
                    return Ok(());
                }
                total += 1;
                let segments: Vec<_> = p
                    .path
                    .split('/')
                    .filter(|s| !s.is_empty())
                    .take(3)
                    .collect();
                let mut prefix = String::from("/");
                for segment in segments {
                    prefix.push_str(segment);
                    prefix.push('/');
                    *prefixes.entry(prefix.clone()).or_default() += 1;
                }
                if prefixes.len() > 10_000 {
                    return Err("path prefix capacity exceeded; narrow the slice".into());
                }
                if window > 0
                    && (items.len() < window
                        || items.last().is_some_and(|last: &Page| {
                            (&p.url, &p.shard) < (&last.url, &last.shard)
                        }))
                {
                    let at = items
                        .binary_search_by(|a| (&a.url, &a.shard).cmp(&(&p.url, &p.shard)))
                        .unwrap_or_else(|i| i);
                    items.insert(at, p);
                    items.truncate(window);
                }
                Ok(())
            })?;
            Ok::<_, String>((total, prefixes, items))
        })
        .await
        .map_err(|_| "page scan failed")??;
        let mut failures = 0;
        let mut queried = 0;
        if fanout {
            for peer in &self.config.peers {
                queried += 1;
                let mut path = format!("/lake/pages?limit={}&offset=0", window.min(MAX_LIMIT));
                // Peer windows must stay within the same bounded API contract.
                if window > MAX_LIMIT {
                    return Err("federated offset + limit exceeds 2000".into());
                }
                for (k, v) in [
                    ("domain", &s.domain),
                    ("host", &s.host),
                    ("tld", &s.tld),
                    ("path_prefix", &s.path_prefix),
                    ("q", &s.query),
                ] {
                    if let Some(v) = v {
                        path.push_str(&format!("&{k}={}", encode(v)));
                    }
                }
                match self.peer(peer, &path).await {
                    Ok(v) => {
                        let remote: Vec<Page> = serde_json::from_value(v["items"].clone())
                            .map_err(|_| "invalid peer pages")?;
                        total += v["total_pages"].as_u64().ok_or("invalid peer total")? as usize;
                        items.extend(remote);
                        if let Some(ps) = v["path_prefixes"].as_array() {
                            for p in ps {
                                if let (Some(k), Some(n)) =
                                    (p["prefix"].as_str(), p["page_count"].as_u64())
                                {
                                    *prefixes.entry(k.to_string()).or_default() += n;
                                }
                            }
                        }
                    }
                    Err(_) => failures += 1,
                }
                if prefixes.len() > 10_000 {
                    return Err("federated path prefix capacity exceeded".into());
                }
                items.sort_by(|a, b| a.url.cmp(&b.url).then_with(|| a.shard.cmp(&b.shard)));
                items.truncate(window);
            }
        }
        let items: Vec<_> = items.into_iter().skip(offset).take(limit).collect();
        Ok(
            serde_json::json!({"total_pages":total,"domain":s.domain.unwrap_or_default(),"returned":items.len(),"offset":offset,"limit":limit,"items":items,"path_prefixes":prefixes.into_iter().map(|(prefix,page_count)|serde_json::json!({"prefix":prefix,"page_count":page_count})).collect::<Vec<_>>(),"peers_queried":queried,"peers_failed":failures}),
        )
    }
    pub async fn source(&self, mut s: Slice, limit: usize) -> Result<Vec<Page>> {
        if limit > MAX_LIMIT {
            return Err("source limit exceeds 2000".into());
        }
        if let Some(query) = s.query.take().filter(|q| !q.trim().is_empty()) {
            let snapshot = self.lake.pin().await;
            let q = query.clone();
            let filter = s.clone();
            let mut hits = tokio::task::spawn_blocking(move || {
                iotadb::corpus_ingest::search_sharded_lake_filtered(
                    &snapshot,
                    "crawl_shard",
                    &q,
                    limit,
                    None,
                    &|r| Page::from_record(r.clone(), "").is_some_and(|p| p.matches(&filter)),
                )
            })
            .await
            .map_err(|_| "search worker failed")?
            .map_err(|e| e.to_string())?;
            for peer in &self.config.peers {
                let mut path = format!("/lake/search?q={}&limit={limit}", encode(&query));
                for (key, value) in [
                    ("domain", &s.domain),
                    ("tld", &s.tld),
                    ("host", &s.host),
                    ("path_prefix", &s.path_prefix),
                ] {
                    if let Some(value) = value {
                        path += &format!("&{key}={}", encode(value));
                    }
                }
                let v = self.peer(peer, &path).await?;
                let remote: Vec<iotadb::corpus_ingest::ShardedSearchResult> =
                    serde_json::from_value(v["results"].clone())
                        .map_err(|_| "invalid peer hits")?;
                hits.extend(remote);
                hits.sort_by(|a, b| {
                    b.score
                        .total_cmp(&a.score)
                        .then_with(|| a.canonical_url.cmp(&b.canonical_url))
                });
                hits.truncate(limit);
            }
            let mut seen = BTreeSet::new();
            return Ok(hits
                .into_iter()
                .filter_map(|h| {
                    let (host, domain, _, path) = address(&h.canonical_url)?;
                    Some(Page {
                        url: h.canonical_url,
                        host,
                        domain,
                        path,
                        title: h.title,
                        excerpt: h.excerpt,
                        content_hash: h.content_sha256,
                        captured_at: h.warc_date,
                        shard: h.shard,
                    })
                })
                .filter(|p| p.matches(&s) && seen.insert(p.url.clone()))
                .take(limit)
                .collect());
        }
        let v = self.pages(s, 0, limit, true).await?;
        if v["peers_failed"].as_u64().unwrap_or(0) > 0 {
            return Err("source peer unavailable; refusing partial materialization".into());
        }
        serde_json::from_value(v["items"].clone()).map_err(|_| "invalid source pages".into())
    }
    async fn handle(&self, req: Request, kind: &str) -> Response {
        let p = params(&req);
        let fanout = req.headers().get("x-iotadb-internal-hop").is_none()
            && req.headers().get("x-iotadb-hop").is_none();
        if kind == "pages" {
            let slice = Slice {
                domain: p.get("domain").cloned(),
                host: p.get("host").cloned(),
                tld: p.get("tld").map(|t| normalize_tld(t)),
                path_prefix: p.get("path_prefix").cloned(),
                query: p.get("q").cloned(),
                limit: None,
            };
            return match self
                .pages(
                    slice,
                    number(&p, "offset", 0),
                    number(&p, "limit", 50),
                    fanout,
                )
                .await
            {
                Ok(v) => json(StatusCode::OK, &v),
                Err(e) => error(e),
            };
        }
        let _permit = match self.catalog_requests.clone().try_acquire_owned() {
            Ok(p) => p,
            Err(_) => {
                return CatalogUnavailable {
                    status: "busy",
                    message: "catalog request capacity is busy".into(),
                }
                .response()
            }
        };
        let collection = req
            .extensions()
            .get::<PathParams>()
            .and_then(|p| p.get("collection"))
            .unwrap_or("crawl_shard");
        let mut c = match self.catalog(collection).await {
            Ok(c) => c,
            Err(e) => return e.response(),
        };
        if kind == "catalog" {
            return json(StatusCode::OK, &*c);
        }
        let mut queried = 0;
        let mut failed = 0;
        if fanout {
            for peer in &self.config.peers {
                queried += 1;
                match self
                    .peer(peer, &format!("/lake/{}/catalog", encode(collection)))
                    .await
                    .and_then(|v| {
                        serde_json::from_value(v).map_err(|_| "invalid peer catalog".into())
                    }) {
                    Ok(other) => {
                        if let Err(e) = Arc::make_mut(&mut c).merge(other, self.limits) {
                            return CatalogUnavailable {
                                status: "capacity_exceeded",
                                message: e,
                            }
                            .response();
                        }
                    }
                    Err(e)
                        if e.contains("warming")
                            || e.contains("capacity_exceeded")
                            || e.contains("busy") =>
                    {
                        return CatalogUnavailable {
                            status: if e.contains("capacity_exceeded") {
                                "capacity_exceeded"
                            } else {
                                "warming"
                            },
                            message: e,
                        }
                        .response()
                    }
                    Err(_) => failed += 1,
                }
            }
        }
        if kind == "stats" {
            let mut tlds = BTreeMap::<String, (u64, u64, u64)>::new();
            let mut hosts = 0;
            for d in c.domains.values() {
                hosts += d.hosts.len();
                let t = tlds.entry(d.tld.clone()).or_default();
                t.0 += 1;
                t.1 += d.hosts.len() as u64;
                t.2 += d.page_count;
            }
            // Term-directory health: whether the addressed search path is live right now. A
            // shard whose directory is missing or stale has every search on it walking every
            // segment again — correct, but the latency the deployment exists to avoid.
            let dir_health =
                iotadb::corpus_ingest::term_directory_health(&*self.lake.pin().await, collection);
            let dirs_current = dir_health
                .iter()
                .filter(|s| s.bound_to_current_head)
                .count();
            let dirs_present = dir_health.iter().filter(|s| s.directory_present).count();
            let shards_total = dir_health.len();
            // Posting-pack health: the contiguous per-term posting lists. A shard whose pack is
            // missing or stale answers from the directory (or the scan) instead — correct, but
            // back to segment reads.
            let pack_health =
                iotadb::corpus_ingest::posting_pack_health(&*self.lake.pin().await, collection);
            let packs_current = pack_health
                .iter()
                .filter(|s| s.bound_to_current_head)
                .count();
            let packs_present = pack_health.iter().filter(|s| s.pack_present).count();
            // Doc-id metadata index health: without it every hit's metadata is reconstructed by
            // walking the shard's metadata chunks again.
            let doc_health =
                iotadb::corpus_ingest::doc_index_health(&*self.lake.pin().await, collection);
            let docs_current = doc_health
                .iter()
                .filter(|s| s.bound_to_current_head)
                .count();
            let docs_present = doc_health.iter().filter(|s| s.index_present).count();
            return json(
                StatusCode::OK,
                &serde_json::json!({"total_docs":c.total_docs,"unique_hosts":hosts,"unique_domains":c.domains.len(),"tld_breakdown":tlds.into_iter().map(|(tld,(domain_count,host_count,page_count))|serde_json::json!({"tld":tld,"domain_count":domain_count,"host_count":host_count,"page_count":page_count})).collect::<Vec<_>>(),"shards":c.shards,"manifest_lines":c.manifest_lines,"index_bytes":c.index_bytes,"peers_queried":queried,"peers_failed":failed,"catalog_built_at":c.catalog_built_at,
                    "term_directory":{"shards":shards_total,"with_directory":dirs_present,"bound_to_current_head":dirs_current,"shards_detail":dir_health.into_iter().map(|s|serde_json::json!({"shard":s.shard,"directory_present":s.directory_present,"current":s.bound_to_current_head})).collect::<Vec<_>>()},
                    "posting_pack":{"shards":pack_health.len(),"with_pack":packs_present,"bound_to_current_head":packs_current,"shards_detail":pack_health.into_iter().map(|s|serde_json::json!({"shard":s.shard,"pack_present":s.pack_present,"current":s.bound_to_current_head})).collect::<Vec<_>>()},
                    "doc_index":{"shards":doc_health.len(),"with_index":docs_present,"bound_to_current_head":docs_current,"shards_detail":doc_health.into_iter().map(|s|serde_json::json!({"shard":s.shard,"index_present":s.index_present,"current":s.bound_to_current_head})).collect::<Vec<_>>()}}),
            );
        }
        let limit = number(&p, "limit", 50);
        let offset = number(&p, "offset", 0);
        if limit > MAX_LIMIT || offset > MAX_WINDOW {
            return error("domain pagination exceeds bounds");
        }
        let mut domains: Vec<_> = c
            .domains
            .values()
            .filter(|d| {
                p.get("tld").is_none_or(|t| normalize_tld(t) == d.tld)
                    && p.get("q")
                        .is_none_or(|q| d.domain.contains(&q.to_lowercase()))
                    && p.get("prefix")
                        .is_none_or(|prefix| d.domain.starts_with(prefix))
            })
            .collect();
        match p.get("sort").map(String::as_str).unwrap_or("pages_desc") {
            "domain_asc" => domains.sort_by(|a, b| a.domain.cmp(&b.domain)),
            "pages_desc" => domains.sort_by(|a, b| {
                b.page_count
                    .cmp(&a.page_count)
                    .then_with(|| a.domain.cmp(&b.domain))
            }),
            _ => return error("invalid domain sort"),
        };
        let total = domains.len();
        let items:Vec<_>=domains.into_iter().skip(offset).take(limit).map(|d|serde_json::json!({"domain":d.domain,"tld":d.tld,"host_count":d.hosts.len(),"page_count":d.page_count,"sample_hosts":d.sample_hosts,"sample_titles":d.sample_titles,"sample_urls":d.sample_urls})).collect();
        json(
            StatusCode::OK,
            &serde_json::json!({"total_domains":total,"returned":items.len(),"offset":offset,"limit":limit,"items":items,"peers_queried":queried,"peers_failed":failed}),
        )
    }
    pub fn router(&self) -> Router {
        let mut r = Router::new();
        for (path, kind) in [
            ("/lake/stats", "stats"),
            ("/lake/:collection/stats", "stats"),
            ("/lake/domains", "domains"),
            ("/lake/pages", "pages"),
            ("/lake/:collection/catalog", "catalog"),
        ] {
            let e = self.clone();
            r = r.route(Method::GET, path, move |req| {
                let e = e.clone();
                async move { e.handle(req, kind).await }
            });
        }
        r
    }
}
fn number(p: &BTreeMap<String, String>, key: &str, default: usize) -> usize {
    p.get(key)
        .map(|s| s.parse().unwrap_or(usize::MAX))
        .unwrap_or(default)
}
fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn metadata(urls: &[String]) -> Vec<u8> {
        iotadb::corpus_ingest::encode_metadata_tsv(
            &urls
                .iter()
                .enumerate()
                .map(|(i, url)| DocMetadataRecord {
                    doc_id: i as u64,
                    canonical_url: url.clone(),
                    content_sha256: String::new(),
                    warc_record_id: String::new(),
                    warc_date: String::new(),
                    title: "Science".into(),
                    excerpt: "climate".into(),
                })
                .collect::<Vec<_>>(),
        )
    }
    #[tokio::test]
    async fn background_warming_keeps_search_and_previous_snapshot_available() {
        let mut lake = Lorelake::new(64, 256, 1024);
        lake.commit(
            "crawl_shard_0",
            &metadata(&[
                "https://one.au/a".into(),
                "https://two.au/b".into(),
                "https://three.au/c".into(),
            ]),
        );
        let shared = Versioned::new(lake);
        let e = Explorer::new(shared.clone(), ClusterConfig::default());
        let gate = e.build_slots.clone().acquire_owned().await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(1), e.warm())
            .await
            .unwrap()
            .unwrap();
        for kind in ["stats", "domains"] {
            let r = e
                .handle(
                    Request::new(Method::GET, format!("/lake/{kind}").parse().unwrap()),
                    kind,
                )
                .await;
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
            let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            assert_eq!(v["status"], "warming");
            assert!(v.get("total_docs").is_none());
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let router = crate::lake_api::configured_router(
            shared.clone(),
            None,
            ClusterConfig::default(),
            None,
        )
        .merge(e.router());
        let server = tokio::spawn(iotadb::http_stack::serve(("127.0.0.1", port), router));
        let mut served = false;
        for _ in 0..100 {
            if let Ok(r) = Client::new()
                .get(format!("http://127.0.0.1:{port}/lake/search?q=climate"))
                .send()
                .await
            {
                assert_eq!(r.status(), StatusCode::OK);
                served = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(served, "search must bind while catalog is blocked");
        drop(gate);
        let old = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if let Ok(c) = e.catalog("crawl_shard").await {
                    break c;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(old.total_docs, 3);
        let gate = e.build_slots.clone().acquire_owned().await.unwrap();
        shared
            .write(|l| {
                l.commit(
                    "crawl_shard_added",
                    &metadata(&["https://four.au/d".into()]),
                );
            })
            .await;
        e.warm().await.unwrap();
        assert_eq!(
            e.catalog("crawl_shard").await.ok().unwrap().total_docs,
            3,
            "completed snapshot remains available during refresh"
        );
        shared
            .write(|l| {
                l.commit(
                    "crawl_shard_latest",
                    &metadata(&["https://five.au/e".into()]),
                );
            })
            .await;
        e.warm().await.unwrap();
        drop(gate);
        for i in 0..100 {
            // Inspect without catalog(), which itself schedules ref changes: publication
            // must follow the queued reload even when no client asks for a refresh.
            let docs = e.cache.lock().unwrap()["crawl_shard"]
                .snapshot
                .as_ref()
                .unwrap()
                .total_docs;
            if docs == 5 {
                break;
            }
            assert!(i < 99, "coalesced refresh did not publish");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        server.abort();
    }
    #[test]
    fn compact_host_fingerprints_and_sample_budgets() {
        let mut lake = Lorelake::new(64, 256, 1024);
        let urls: Vec<_> = (0..10_000)
            .map(|i| format!("https://subdomain-with-long-name-{i}.example.com.au/path"))
            .collect();
        lake.commit("crawl_shard_0", &metadata(&urls));
        let c = Catalog::build(
            &lake,
            "crawl_shard",
            CatalogLimits {
                domains: MAX_DOMAINS,
                hosts: MAX_HOSTS,
            },
        )
        .unwrap();
        let d = c.domains.values().next().unwrap();
        assert_eq!(c.domains.len(), 1);
        assert_eq!(d.hosts.len(), 10_000);
        assert_eq!(std::mem::size_of_val(d.hosts.first().unwrap()), 8);
        assert_eq!(d.sample_hosts.len(), 3);
        assert!(d.sample_titles.iter().all(|v| v.len() <= 96));
        assert!(d.sample_urls.iter().all(|v| v.len() <= 256));
        assert_eq!(sample_text(&"é".repeat(1000), 96).len(), 96);
        assert_eq!(MAX_DOMAINS, 2_000_000);
        assert_eq!(MAX_HOSTS, 4_000_000);
    }
    #[test]
    fn australian_domains() {
        for (url, domain, tld) in [
            ("https://www.foo.com.au/a", "foo.com.au", ".com.au"),
            ("https://data.bom.gov.au", "bom.gov.au", ".gov.au"),
            ("https://x.uni.edu.au", "uni.edu.au", ".edu.au"),
            ("https://www.csiro.au/", "csiro.au", ".au"),
            (
                "https://x.school.nsw.edu.au",
                "school.nsw.edu.au",
                ".nsw.edu.au",
            ),
            ("https://foo.nsw.au", "foo.nsw.au", ".nsw.au"),
        ] {
            let a = address(url).unwrap();
            assert_eq!(a.1, domain);
            assert_eq!(a.2, tld);
        }
    }
}

//! Dataset snapshot resolution and bounded atomic publication over the existing Lorelake object refs.
//! Not a general Hugging Face Hub implementation; no separate store or auth plane.
use iotadb::http_stack::{header_value, Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::{sha256_bytes as digest, Lorelake, Versioned};
use serde::{Deserialize, Serialize};
use base64::{engine::general_purpose::STANDARD, Engine};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

#[derive(Clone, Deserialize, Serialize)]
struct File {
    path: String,
    sha256: String,
    size: usize,
    #[serde(default, skip_serializing_if = "is_false")]
    lfs: bool,
}
fn is_false(v: &bool) -> bool { !*v }
#[derive(Clone, Deserialize, Serialize)]
struct Manifest {
    version: u32,
    files: Vec<File>,
}

pub(crate) fn component(s: &str) -> bool {
    !s.is_empty() && s.len() <= 96 && s != "." && s != ".."
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
pub(crate) fn hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn error(status: StatusCode) -> Response {
    Response::new(status, Vec::new())
}
fn object(lake: &Lorelake, name: &str, limit: usize) -> Option<Vec<u8>> {
    let hash = lake.resolve_ref(name)?;
    if lake.get_version(&hash)?.total_bytes > limit {
        return None;
    }
    lake.checkout(&hash)
}

/// Repository kind is part of the ref and LFS capability domain. Existing
/// dataset refs and LFS ids remain byte-compatible.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind { Dataset, Model }
impl Kind {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s { "dataset" => Some(Self::Dataset), "model" => Some(Self::Model), _ => None }
    }
    pub(crate) fn scope(self) -> &'static str {
        match self { Self::Dataset => "dataset", Self::Model => "model" }
    }
    pub(crate) fn valid_repo(self, org: &str, repo: &str) -> bool {
        component(org) && component(repo) && (self == Self::Dataset ||
            !matches!(org, "api" | "s3" | "datasets" | "models" | "spaces" | "blob" |
                "hub-lfs" | "lake" | "plan" | "memory" | "auth" | "rel" | "health" | "metrics"))
    }
    fn root(self, org: &str, repo: &str) -> String {
        let prefix = match self { Self::Dataset => "hf", Self::Model => "hf-models" };
        format!("{prefix}/{org}/{repo}")
    }
    fn lfs_id(self, org: &str, repo: &str) -> String {
        match self {
            Self::Dataset => crate::hub_lfs::repo_id(org, repo),
            Self::Model => digest(format!("model:{org}/{repo}").as_bytes()),
        }
    }
}

#[derive(Clone, Copy)]
enum View {
    Info,
    Refs,
    Tree,
    File,
}

async fn resolve(state: Versioned<Lorelake>, req: Request, view: View, kind: Kind) -> Response {
    let Some(p) = req.extensions().get::<PathParams>() else {
        return error(StatusCode::BAD_REQUEST);
    };
    let (Some(org), Some(repo)) = (p.get("org"), p.get("repo")) else {
        return error(StatusCode::BAD_REQUEST);
    };
    let revision = p.get("revision").unwrap_or("main");
    if !kind.valid_repo(org, repo) || !(revision == "main" || hex(revision)) {
        return error(StatusCode::BAD_REQUEST);
    }
    // Resolve the mutable alias and all immutable data from ONE pinned snapshot.
    let lake = state.pin().await;
    let root = kind.root(org, repo);
    let commit = if revision == "main" {
        let Some(alias) = object(&lake, &format!("{root}/main"), 64) else {
            return error(StatusCode::NOT_FOUND);
        };
        let Ok(commit) = String::from_utf8(alias) else {
            return error(StatusCode::INTERNAL_SERVER_ERROR);
        };
        commit
    } else {
        revision.to_owned()
    };
    if !hex(&commit) {
        return error(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let Some(bytes) = object(&lake, &format!("{root}/revisions/{commit}"), 4_000_000) else {
        return error(StatusCode::NOT_FOUND);
    };
    if digest(&bytes) != commit || bytes.len() > 4_000_000 {
        return error(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let mut names = std::collections::HashSet::new();
    if manifest.version != 1 || manifest.files.len() > 10_000
        || manifest.files.iter().any(|f| !hex(&f.sha256) || (!f.lfs && f.size > LIMIT)
            || !f.path.split('/').all(component) || !names.insert(&f.path)) {
        return error(StatusCode::INTERNAL_SERVER_ERROR);
    }
    if matches!(view, View::Refs) {
        return json(200, serde_json::json!({"branches":[{"name":"main","ref":"refs/heads/main","targetCommit":commit}],"tags":[],"converts":[]}));
    }
    if matches!(view, View::Tree) {
        // The snapshot client asks for a recursive root listing. No Git tree
        // objects or expanded security/commit metadata are synthesized.
        let query = req.uri().path_and_query().split_once('?').map(|(_, q)| q).unwrap_or("");
        if !query.split('&').any(|q| q == "recursive=true")
            || query.split('&').any(|q| q == "expand=true") {
            return error(StatusCode::BAD_REQUEST);
        }
        let files: Vec<_> = manifest.files.iter().map(|f| serde_json::json!({
            "type": "file", "path": f.path, "size": f.size, "oid": f.sha256, "lfs": if f.lfs { serde_json::json!({"oid": f.sha256, "size": f.size, "pointerSize": 0}) } else { serde_json::Value::Null }
        })).collect();
        return Response::new(StatusCode::OK, serde_json::to_vec(&files).unwrap())
            .with_header("content-type", header_value("application/json"));
    }
    if matches!(view, View::Info) {
        let siblings: Vec<_> = manifest.files.iter().map(|f| serde_json::json!({
            "rfilename": f.path, "size": f.size, "blobId": f.sha256,
            "lfs": if f.lfs { serde_json::json!({"sha256": f.sha256, "size": f.size, "pointerSize": 0}) } else { serde_json::Value::Null }
        })).collect();
        let body = serde_json::json!({
            "id": format!("{org}/{repo}"), "sha": commit, "private": true, "siblings": siblings
        });
        return Response::new(StatusCode::OK, body.to_string().into_bytes())
            .with_header("content-type", header_value("application/json"));
    }
    let Some(path) = p.get("path") else {
        return error(StatusCode::BAD_REQUEST);
    };
    let Some(file) = manifest.files.iter().find(|f| f.path == path) else {
        return error(StatusCode::NOT_FOUND);
    };
    if file.lfs {
        let Some(lfs) = crate::hub_lfs::active() else { return error(StatusCode::INTERNAL_SERVER_ERROR); };
        let repo_id = kind.lfs_id(org, repo);
        if !crate::hub_lfs::exists(lfs, &repo_id, &file.sha256, file.size as u64) {
            return error(StatusCode::INTERNAL_SERVER_ERROR);
        }
        let uri = crate::hub_lfs::url(lfs, "GET", &repo_id, &file.sha256, file.size as u64);
        return Response::new(StatusCode::from_u16(302).unwrap(), Vec::new())
            .with_header("location", header_value(uri))
            .with_header("content-length", header_value("0"))
            .with_header("x-linked-size", header_value(file.size.to_string()))
            .with_header("x-linked-etag", header_value(format!("\"{}\"", file.sha256)))
            .with_header("x-repo-commit", header_value(commit))
            .with_header("cache-control", header_value("private, no-store"));
    }
    let name = format!("{root}/objects/{}", file.sha256);
    // HEAD uses the stored version metadata, without materializing the file.
    let Some(hash) = lake.resolve_ref(&name) else {
        return error(StatusCode::NOT_FOUND);
    };
    if lake.get_version(&hash).map(|v| v.total_bytes) != Some(file.size) {
        return error(StatusCode::INTERNAL_SERVER_ERROR);
    }
    let body = if req.method() == Method::HEAD {
        Vec::new()
    } else {
        let Some(body) = lake.checkout(&hash) else {
            return error(StatusCode::INTERNAL_SERVER_ERROR);
        };
        if body.len() != file.size || digest(&body) != file.sha256 {
            return error(StatusCode::INTERNAL_SERVER_ERROR);
        }
        body
    };
    Response::new(StatusCode::OK, body)
        .with_header("content-type", header_value("application/octet-stream"))
        .with_header("content-length", header_value(file.size.to_string()))
        .with_header("etag", header_value(format!("\"{}\"", file.sha256)))
        .with_header("x-repo-commit", header_value(commit))
}

pub fn router(lake: Versioned<Lorelake>, dir: PathBuf) -> Router {
    let mut router = Router::new();
    for (kind, api, files) in [
        (Kind::Dataset, "/api/datasets", "/datasets"),
        (Kind::Model, "/api/models", ""),
    ] {
        for (method, path, view) in [
            (Method::GET, format!("{api}/:org/:repo"), View::Info),
            (Method::GET, format!("{api}/:org/:repo/revision/:revision"), View::Info),
            (Method::GET, format!("{api}/:org/:repo/tree/:revision"), View::Tree),
            (Method::GET, format!("{api}/:org/:repo/refs"), View::Refs),
            (Method::GET, format!("{files}/:org/:repo/resolve/:revision/*path"), View::File),
            (Method::HEAD, format!("{files}/:org/:repo/resolve/:revision/*path"), View::File),
        ] {
            let lake = lake.clone();
            router = router.route(method, &path, move |req| resolve(lake.clone(), req, view, kind));
        }
        let batch_lake = lake.clone();
        router = router.route(Method::POST, &format!("{files}/:org/:repo/info/lfs/objects/batch"),
            move |req| lfs_batch(batch_lake.clone(), req, kind));
        for (path, action) in [
            (format!("{api}/:org/:repo/preupload/:revision"), Action::Preupload),
            (format!("{api}/:org/:repo/commit/:revision"), Action::Commit),
        ] {
            let lake = lake.clone();
            let dir = Arc::new(dir.clone());
            router = router.route(Method::POST, &path, move |req| write(lake.clone(), dir.clone(), req, action, kind));
        }
    }
    router = router.route(Method::POST, "/api/validate-yaml", validate_card);
    let list_lake = lake.clone();
    router = router.route(Method::GET, "/api/models", move |req| list_models(list_lake.clone(), req));
    let dir = Arc::new(dir);
    router = router.route(Method::POST, "/api/repos/create", move |req| {
        write(lake.clone(), dir.clone(), req, Action::Create, Kind::Dataset)
    });
    router
}

/// Stateless compatibility preflight. Like the edge gateway, check boundaries
/// and report the absence of full Hub YAML schema validation explicitly.
async fn validate_card(req: Request) -> Response {
    let invalid = |status, message| json(status, serde_json::json!({"errors":[{"message":message}]}));
    if req.body().len() > LIMIT { return invalid(413, "card exceeds preflight limit"); }
    let Ok(input) = serde_json::from_slice::<serde_json::Value>(req.body()) else {
        return invalid(400, "invalid card");
    };
    if input["repoType"].as_str().and_then(Kind::parse).is_none() {
        return invalid(400, "unsupported card kind");
    }
    let Some(content) = input["content"].as_str() else { return invalid(400, "invalid card"); };
    let mut lines = content.lines();
    if lines.next() != Some("---") { return json(200, serde_json::json!({"warnings":[]})); }
    if !lines.any(|line| line == "---") { return invalid(400, "unclosed YAML front matter"); }
    json(200, serde_json::json!({"warnings":[{"message":"Only front matter boundaries checked. YAML schema validation unavailable."}]}))
}

async fn list_models(state: Versioned<Lorelake>, req: Request) -> Response {
    let query = req.uri().path_and_query().split_once('?').map(|(_, q)| q).unwrap_or("");
    let (mut author, mut search, mut limit) = (None, None, 100usize);
    for item in query.split('&').filter(|s| !s.is_empty()) {
        let Some((key, value)) = item.split_once('=') else { return failure(400, "invalid query"); };
        match key {
            "author" if component(value) => author = Some(value),
            "search" if component(value) => search = Some(value.to_ascii_lowercase()),
            "limit" => match value.parse::<usize>() {
                Ok(n) if (1..=1000).contains(&n) => limit = n,
                _ => return failure(400, "invalid limit"),
            },
            _ => return failure(400, "unsupported model list filter"),
        }
    }
    let lake = state.pin().await;
    let mut models = Vec::new();
    let mut refs = lake.list_refs();
    refs.sort();
    for name in refs {
        let Some(id) = name.strip_prefix("hf-models/").and_then(|n| n.strip_suffix("/main")) else { continue };
        let Some((org, repo)) = id.split_once('/') else { continue };
        if !Kind::Model.valid_repo(org, repo) || author.is_some_and(|a| a != org)
            || search.as_ref().is_some_and(|s| !id.to_ascii_lowercase().contains(s)) { continue; }
        let Ok((head, _)) = current(&lake, &Kind::Model.root(org, repo)) else { continue };
        models.push(serde_json::json!({"id": id, "sha": head, "private": true}));
        if models.len() == limit { break; }
    }
    json(200, serde_json::Value::Array(models))
}

#[derive(Clone, Copy)]
enum Action { Create, Preupload, Commit }
const LIMIT: usize = 4_000_000;

fn json(status: u16, body: serde_json::Value) -> Response {
    Response::new(StatusCode::from_u16(status).unwrap(), serde_json::to_vec(&body).unwrap())
        .with_header("content-type", header_value("application/json"))
}
fn failure(status: u16, message: &str) -> Response {
    json(status, serde_json::json!({"error": message}))
}
fn valid_path(path: &str) -> bool {
    path.len() <= 1024 && path.split('/').all(component)
}
fn current(lake: &Lorelake, root: &str) -> Result<(String, Manifest), &'static str> {
    let head = object(lake, &format!("{root}/main"), 64).ok_or("missing dataset")?;
    let head = String::from_utf8(head).map_err(|_| "invalid head")?;
    if !hex(&head) { return Err("invalid head"); }
    let bytes = object(lake, &format!("{root}/revisions/{head}"), LIMIT).ok_or("missing manifest")?;
    if digest(&bytes) != head { return Err("invalid manifest"); }
    let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| "invalid manifest")?;
    let mut seen = std::collections::HashSet::new();
    if manifest.version != 1 || manifest.files.len() > 10_000 || manifest.files.iter()
        .any(|f| !valid_path(&f.path) || !hex(&f.sha256) || (!f.lfs && f.size > LIMIT) || !seen.insert(&f.path)) {
        return Err("invalid manifest");
    }
    Ok((head, manifest))
}
fn save(lake: &mut Lorelake, root: &str, manifest: &Manifest) -> Result<(String, bool), &'static str> {
    let bytes = serde_json::to_vec(manifest).map_err(|_| "invalid manifest")?;
    if bytes.len() > LIMIT || manifest.files.len() > 10_000 { return Err("manifest limit"); }
    let head = digest(&bytes);
    let name = format!("{root}/revisions/{head}");
    let mut changed = false;
    if lake.resolve_ref(&name).is_none() {
        lake.commit(&name, &bytes);
        changed = true;
    } else if object(lake, &name, LIMIT).as_deref() != Some(bytes.as_slice()) {
        return Err("immutable revision conflict");
    }
    let alias = format!("{root}/main");
    if object(lake, &alias, 64).as_deref() != Some(head.as_bytes()) {
        lake.commit(&alias, head.as_bytes());
        changed = true;
    }
    Ok((head, changed))
}
fn repo_url(req: &Request, org: &str, repo: &str, kind: Kind) -> Option<String> {
    // Deployment may specify its canonical external origin. Otherwise only
    // allow a loopback Host for the disposable native test server.
    let origin = std::env::var("IOTADB_HUB_ORIGIN").ok().or_else(|| {
        let host = req.headers().get("host")?.to_str().ok()?;
        let port = host.strip_prefix("127.0.0.1:")?;
        port.parse::<u16>().ok()?;
        Some(format!("http://{host}"))
    })?;
    if !(origin.starts_with("https://") || origin.starts_with("http://127.0.0.1:"))
        || origin.trim_end_matches('/').contains(['?', '#', '@', '\r', '\n']) {
        return None;
    }
    let prefix = if kind == Kind::Dataset { "/datasets" } else { "" };
    Some(format!("{}{prefix}/{org}/{repo}", origin.trim_end_matches('/')))
}
fn tx_error(e: iotadb::s3::WriteError) -> Response {
    match e {
        iotadb::s3::WriteError::Precondition("missing dataset") => failure(404, "dataset not found"),
        iotadb::s3::WriteError::Precondition("already exists") => failure(409, "dataset already exists"),
        iotadb::s3::WriteError::Precondition("stale parent") => failure(409, "parent commit changed"),
        iotadb::s3::WriteError::Precondition(_) => failure(400, "invalid commit"),
        iotadb::s3::WriteError::Durability(_) => failure(500, "durable publication failed"),
    }
}
enum Edit { Add(String, Vec<u8>), AddLfs(String, String, usize), Remove(String), RemoveFolder(String) }

async fn lfs_batch(state: Versioned<Lorelake>, req: Request, kind: Kind) -> Response {
    let Some(lfs) = crate::hub_lfs::active() else { return failure(501, "Hub LFS disabled"); };
    let Some(p) = req.extensions().get::<PathParams>() else { return failure(400, "invalid path"); };
    let (Some(org), Some(repo)) = (p.get("org"), p.get("repo").and_then(|v| v.strip_suffix(".git"))) else {
        return failure(400, "invalid repository");
    };
    if !kind.valid_repo(org, repo) { return failure(400, "invalid repository"); }
    let Ok(input) = serde_json::from_slice::<serde_json::Value>(req.body()) else { return failure(400, "invalid batch"); };
    let download = input["operation"] == "download";
    if (!download && input["operation"] != "upload") || input.get("hash_algo").is_some_and(|v| v != "sha256")
        || input.get("ref").is_some_and(|v| v["name"] != "main" && v["name"] != "refs/heads/main")
        || input["transfers"].as_array().is_some_and(|a| !a.iter().any(|v| v == "basic")) {
        return failure(400, "only basic SHA-256 transfers on main are supported");
    }
    let Some(objects) = input["objects"].as_array().filter(|v| v.len() <= 256) else { return failure(400, "invalid objects"); };
    let lake = state.pin().await;
    let Ok((_, manifest)) = current(&lake, &kind.root(org, repo)) else { return failure(404, "dataset not found"); };
    let repo_id = kind.lfs_id(org, repo);
    let mut out = Vec::new();
    for obj in objects {
        let (Some(oid), Some(size)) = (obj["oid"].as_str().filter(|v| hex(v)), obj["size"].as_u64().filter(|v| *v <= lfs.max_bytes)) else {
            return failure(400, "invalid LFS oid or size");
        };
        let mut item = serde_json::json!({"oid": oid, "size": size, "authenticated": true});
        if download {
            if manifest.files.iter().any(|f| f.lfs && f.sha256 == oid && f.size as u64 == size)
                && crate::hub_lfs::exists(lfs, &repo_id, oid, size) {
                item["actions"] = serde_json::json!({"download": {"href": crate::hub_lfs::url(lfs, "GET", &repo_id, oid, size), "expires_in": 900}});
            } else {
                item["error"] = serde_json::json!({"code": 404, "message": "published object not found"});
            }
        } else if !crate::hub_lfs::exists(lfs, &repo_id, oid, size) {
            item["actions"] = serde_json::json!({"upload": {"href": crate::hub_lfs::url(lfs, "PUT", &repo_id, oid, size), "expires_in": 900}});
        }
        out.push(item);
    }
    json(200, serde_json::json!({"transfer": "basic", "objects": out, "hash_algo": "sha256"}))
}

async fn write(state: Versioned<Lorelake>, dir: Arc<PathBuf>, req: Request, action: Action, kind: Kind) -> Response {
    if req.body().len() > 8_000_000 { return failure(413, "request too large"); }
    if matches!(action, Action::Create) {
        let Ok(input) = serde_json::from_slice::<serde_json::Value>(req.body()) else { return failure(400, "invalid create"); };
        let (Some(org), Some(repo)) = (input["organization"].as_str(), input["name"].as_str()) else { return failure(400, "namespace/name required"); };
        let Some(kind) = input.get("type").map_or(Some("model"), |v| v.as_str()).and_then(Kind::parse) else { return failure(400, "unsupported repository type"); };
        if !kind.valid_repo(org, repo)
            || input["visibility"].as_str().is_some_and(|v| v != "private")
            || input["private"] == false {
            return failure(400, "private repository only");
        }
        let Some(url) = repo_url(&req, org, repo, kind) else { return failure(400, "configure IOTADB_HUB_ORIGIN"); };
        let root = kind.root(org, repo);
        return match iotadb::s3::durable_transaction(&state, &dir, |lake| {
            if lake.resolve_ref(&format!("{root}/main")).is_some() { return Err("already exists"); }
            save(lake, &root, &Manifest {version: 1, files: vec![]})
        }).await {
            Ok(_) => json(200, serde_json::json!({"url": url})),
            Err(iotadb::s3::WriteError::Precondition("already exists")) => json(409, serde_json::json!({"url": url, "error": "dataset already exists"})),
            Err(e) => tx_error(e),
        };
    }
    let Some(params) = req.extensions().get::<PathParams>() else { return failure(400, "invalid path"); };
    let (Some(org), Some(repo)) = (params.get("org"), params.get("repo")) else { return failure(400, "invalid dataset"); };
    if !kind.valid_repo(org, repo) || params.get("revision") != Some("main") {
        return failure(400, "only main is writable");
    }
    if req.uri().path_and_query().split_once('?').is_some_and(|(_, q)| !q.is_empty()) {
        return failure(400, "unsupported write query");
    }
    let root = kind.root(org, repo);
    if matches!(action, Action::Preupload) {
        let Ok(input) = serde_json::from_slice::<serde_json::Value>(req.body()) else { return failure(400, "invalid preupload"); };
        let Some(files) = input["files"].as_array() else { return failure(400, "files required"); };
        if files.len() > 256 || files.iter().any(|f| !f["path"].as_str().is_some_and(valid_path)
            || !f["size"].as_u64().is_some_and(|s| s <= crate::hub_lfs::active().map_or(LIMIT as u64, |l| l.max_bytes.max(LIMIT as u64)))) {
            return failure(400, "unsupported file");
        }
        let lake = state.pin().await;
        if current(&lake, &root).is_err() { return failure(404, "dataset not found"); }
        // Larger additions use the streaming LFS listener when configured.
        if input.get("gitIgnore").is_some_and(|v| !v.is_null()) { return failure(400, "git ignore unsupported"); }
        let files: Vec<_> = files.iter().map(|f| serde_json::json!({
            "path": f["path"], "uploadMode": if f["size"].as_u64().unwrap() > LIMIT as u64 { "lfs" } else { "regular" }, "shouldIgnore": false
        })).collect();
        return json(200, serde_json::json!({"files": files}));
    }
    let Some(url) = repo_url(&req, org, repo, kind) else { return failure(400, "configure IOTADB_HUB_ORIGIN"); };
    let mut lines = req.body().split(|b| *b == b'\n').filter(|l| !l.is_empty());
    let Some(header) = lines.next().and_then(|l| serde_json::from_slice::<serde_json::Value>(l).ok()) else { return failure(400, "header required"); };
    if header["key"] != "header" || !header["value"]["summary"].is_string() { return failure(400, "invalid header"); }
    let parent = header["value"]["parentCommit"].as_str().map(str::to_owned);
    if header["value"].get("parentCommit").is_some() && !parent.as_ref().is_some_and(|p| {
        (p.len() == 40 || p.len() == 64) && p.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    }) { return failure(400, "invalid parent commit"); }
    let mut edits = Vec::new();
    for line in lines {
        if edits.len() >= 256 { return failure(400, "too many operations"); }
        let Ok(item) = serde_json::from_slice::<serde_json::Value>(line) else { return failure(400, "invalid operation"); };
        let Some(path) = item["value"]["path"].as_str().filter(|p| valid_path(p)) else { return failure(400, "invalid file path"); };
        let edit = match item["key"].as_str() {
            Some("file") if item["value"]["encoding"] == "base64" => {
                let Some(content) = item["value"]["content"].as_str() else { return failure(400, "missing content"); };
                let Ok(data) = STANDARD.decode(content) else { return failure(400, "invalid base64"); };
                if data.len() > LIMIT { return failure(413, "file limit"); }
                Edit::Add(path.to_owned(), data)
            }
            Some("lfsFile") if item["value"]["algo"] == "sha256" => {
                let Some(oid) = item["value"]["oid"].as_str().filter(|v| hex(v)) else { return failure(400, "invalid LFS digest"); };
                let Some(size) = item["value"]["size"].as_u64().and_then(|v| usize::try_from(v).ok()) else { return failure(400, "invalid LFS size"); };
                Edit::AddLfs(path.to_owned(), oid.to_owned(), size)
            }
            Some("deletedFile") => Edit::Remove(path.to_owned()),
            Some("deletedFolder") => Edit::RemoveFolder(path.to_owned()),
            _ => return failure(400, "unsupported operation"),
        };
        edits.push(edit);
    }
    match iotadb::s3::durable_transaction(&state, &dir, |lake| {
        let (head, manifest) = current(lake, &root)?;
        if parent.as_ref().is_some_and(|p| !head.starts_with(p)) { return Err("stale parent"); }
        let mut files: BTreeMap<_, _> = manifest.files.into_iter().map(|f| (f.path.clone(), f)).collect();
        let mut changed = false;
        for edit in edits {
            match edit {
                Edit::Add(path, data) => {
                    let sha256 = digest(&data);
                    let name = format!("{root}/objects/{sha256}");
                    if lake.resolve_ref(&name).is_none() {
                        lake.commit(&name, &data);
                        changed = true;
                    } else if object(lake, &name, LIMIT).as_deref() != Some(data.as_slice()) { return Err("immutable object conflict"); }
                    files.insert(path.clone(), File { path, sha256, size: data.len(), lfs: false });
                }
                Edit::AddLfs(path, sha256, size) => {
                    let lfs = crate::hub_lfs::active().ok_or("LFS disabled")?;
                    if !crate::hub_lfs::exists(lfs, &kind.lfs_id(org, repo), &sha256, size as u64) {
                        return Err("LFS object missing or incorrect");
                    }
                    files.insert(path.clone(), File { path, sha256, size, lfs: true });
                }
                Edit::Remove(path) => { if files.remove(&path).is_none() { return Err("missing file"); } }
                Edit::RemoveFolder(path) => {
                    let prefix = format!("{path}/");
                    let count = files.len();
                    files.retain(|p, _| !p.starts_with(&prefix));
                    if files.len() == count { return Err("missing folder"); }
                }
            }
        }
        let (head, updated) = save(lake, &root, &Manifest {version: 1, files: files.into_values().collect()})?;
        Ok((head, changed || updated))
    }).await {
        Ok(head) => json(200, serde_json::json!({"commitOid": head, "commitUrl": format!("{url}/commit/{head}")})),
        Err(e) => tx_error(e),
    }
}

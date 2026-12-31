//! Read-only dataset snapshot resolution over the existing Lorelake object refs.
//! Not a general Hugging Face Hub implementation; no separate store or auth plane.
use iotadb::http_stack::{header_value, Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::{sha256_bytes as digest, Lorelake, Versioned};
use serde::Deserialize;

#[derive(Deserialize)]
struct File {
    path: String,
    sha256: String,
    size: usize,
}
#[derive(Deserialize)]
struct Manifest {
    version: u32,
    files: Vec<File>,
}

fn component(s: &str) -> bool {
    !s.is_empty() && s.len() <= 96 && s != "." && s != ".."
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn hex(s: &str) -> bool {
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

#[derive(Clone, Copy)]
enum View {
    Info,
    Tree,
    File,
}

async fn resolve(state: Versioned<Lorelake>, req: Request, view: View) -> Response {
    let Some(p) = req.extensions().get::<PathParams>() else {
        return error(StatusCode::BAD_REQUEST);
    };
    let (Some(org), Some(repo)) = (p.get("org"), p.get("repo")) else {
        return error(StatusCode::BAD_REQUEST);
    };
    let revision = p.get("revision").unwrap_or("main");
    if !component(org) || !component(repo) || !(revision == "main" || hex(revision)) {
        return error(StatusCode::BAD_REQUEST);
    }
    // Resolve the mutable alias and all immutable data from ONE pinned snapshot.
    let lake = state.pin().await;
    let root = format!("hf/{org}/{repo}");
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
        || manifest.files.iter().any(|f| !hex(&f.sha256) || f.size > 4_000_000
            || !f.path.split('/').all(component) || !names.insert(&f.path)) {
        return error(StatusCode::INTERNAL_SERVER_ERROR);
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
            "type": "file", "path": f.path, "size": f.size, "oid": f.sha256
        })).collect();
        return Response::new(StatusCode::OK, serde_json::to_vec(&files).unwrap())
            .with_header("content-type", header_value("application/json"));
    }
    if matches!(view, View::Info) {
        let siblings: Vec<_> = manifest.files.iter().map(|f| serde_json::json!({
            "rfilename": f.path, "size": f.size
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

pub fn router(lake: Versioned<Lorelake>) -> Router {
    let mut router = Router::new();
    for (method, path, view) in [
        (Method::GET, "/api/datasets/:org/:repo", View::Info),
        (Method::GET, "/api/datasets/:org/:repo/revision/:revision", View::Info),
        (Method::GET, "/api/datasets/:org/:repo/tree/:revision", View::Tree),
        (Method::GET, "/datasets/:org/:repo/resolve/:revision/*path", View::File),
        (Method::HEAD, "/datasets/:org/:repo/resolve/:revision/*path", View::File),
    ] {
        let lake = lake.clone();
        router = router.route(method, path, move |req| resolve(lake.clone(), req, view));
    }
    router
}

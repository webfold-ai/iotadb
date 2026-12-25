//! Review memory requires a bound Kleis account or a record-only importer.
//! The generic HTTP gate runs first. Never accept a subject or tenant in the request.
use crate::face_auth::{bearer, FaceAuth};
use iotadb::http::SharedPosting;
use iotadb::http_stack::{header_value, Method, PathParams, Request, Response, Router, StatusCode};
use iotadb::memory::review::{Action, Error, Request as ReviewRequest};
use iotadb::viz::xml_escape;
use serde_json::{json, Value};
use std::sync::Arc;

fn response(status: StatusCode, content: Value) -> Response {
    Response::new(status, content.to_string().into_bytes())
        .with_header("content-type", header_value("application/json"))
        .with_header("cache-control", header_value("private, no-store"))
}

// For a same-origin Oxynote document link served through the viewer's authenticated
// gateway. No third-party resources, bearer in the URL, or stored preview on the page.
fn preview(evidence: &Value) -> Response {
    let review = &evidence["review"];
    let field = |key: &str| xml_escape(review[key].as_str().unwrap_or_default());
    let html = format!(
        r#"<!doctype html><meta charset="utf-8"><meta name="viewport" content="width=device-width">
<title>Review evidence</title><main><h1>Review evidence</h1>
<p>{} · Pull request #{}</p><p><code>{}</code></p>
<p>Reviewed by {} on <time>{}</time></p><p>Revision <code>{}</code></p>
<a href="{}" rel="noreferrer">Open source review</a></main>"#,
        field("repo"),
        review["pr"],
        field("file"),
        field("reviewer"),
        field("date"),
        field("revision"),
        field("source_url")
    );
    Response::new(StatusCode::OK, html.into_bytes())
        .with_header("content-type", header_value("text/html; charset=utf-8"))
        .with_header("cache-control", header_value("private, no-store"))
        .with_header(
            "content-security-policy",
            header_value("default-src 'none'; frame-ancestors 'self'; base-uri 'none'"),
        )
        .with_header("referrer-policy", header_value("no-referrer"))
}

fn missing() -> Response {
    response(StatusCode::NOT_FOUND, json!({"error":"unavailable"}))
}

fn viewer(auth: &FaceAuth, meta: &kleis::KeyMeta) -> Result<Option<String>, ()> {
    if !meta.account_bound || meta.scopes.iter().any(|s| s == "iotadb:review:import") {
        return Err(());
    }
    auth.review_binding(&meta.owner_sub)
}

fn run(store: &SharedPosting, auth: &FaceAuth, req: &Request, command: ReviewRequest) -> Response {
    let Some(meta) = bearer(req).and_then(|k| auth.principal(k).ok()) else {
        return missing();
    };
    // Kleis defaults owner_sub to the key owner even for unbound machine keys.
    // Only a verified account binding can exercise a person's grants.
    let (kind, id) = if meta.scopes.iter().any(|s| s == "iotadb:review:import") {
        if meta.account_bound || !matches!(command.action, Action::Record { .. }) {
            return missing();
        }
        // Bind service grants to the issued key, never to a reusable owner name.
        ("importer", &meta.id)
    } else if viewer(auth, &meta).is_ok() {
        ("user", &meta.owner_sub)
    } else {
        return missing();
    };
    if id.is_empty() || id.contains('#') || id.chars().any(char::is_whitespace) {
        return missing();
    }
    let subject = format!("{kind}:{id}");
    let result = store
        .lock()
        .map_err(|_| Error::Storage)
        .and_then(|mut posting| {
            command.apply(&mut posting, &meta.tenant, &subject, |obj, rel| {
                auth.permits(&subject, obj, rel)
            })
        });
    match result {
        Ok(value)
            if req.method() == Method::GET
                && req
                    .headers()
                    .get("accept")
                    .and_then(|h| h.to_str().ok())
                    .is_some_and(|s| s.split(',').any(|item| item.trim() == "text/html")) =>
        {
            preview(&value)
        }
        Ok(value) => response(StatusCode::OK, value),
        Err(Error::Unavailable) => missing(),
        Err(Error::Invalid(field)) => response(
            StatusCode::BAD_REQUEST,
            json!({"error":"invalid", "field":field}),
        ),
        Err(Error::Conflict) => response(
            StatusCode::from_u16(409).unwrap(),
            json!({"error":"conflict"}),
        ),
        Err(Error::Storage) => response(
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({"error":"storage"}),
        ),
    }
}

pub fn router(store: SharedPosting, auth: Arc<FaceAuth>) -> Router {
    let (writer, guard) = (store.clone(), auth.clone());
    let identity = auth.clone();
    Router::new()
        .get("/review/v1/viewer", move |req: Request| {
            let auth = identity.clone();
            async move {
                let Some(meta) = bearer(&req).and_then(|k| auth.principal(k).ok()) else {
                    return missing();
                };
                let Ok(Some(id)) = viewer(&auth, &meta) else {
                    return missing();
                };
                response(
                    StatusCode::OK,
                    json!({
                        "tenant":meta.tenant, "nexus_user_id":id,
                        "actor":format!("user:{}",meta.owner_sub)
                    }),
                )
            }
        })
        .post("/review/v1", move |req: Request| {
            let (writer, guard) = (writer.clone(), guard.clone());
            async move {
                if req.body().len() <= 8192 {
                    if let Ok(command) = serde_json::from_slice(req.body()) {
                        return run(&writer, &guard, &req, command);
                    }
                }
                response(
                    StatusCode::BAD_REQUEST,
                    json!({"error":"invalid review request"}),
                )
            }
        })
        .get(
            "/oxynote/v1/:workspace/:page/:block",
            move |req: Request| {
                let (store, auth) = (store.clone(), auth.clone());
                async move {
                    let param = |key: &str| {
                        req.extensions()
                            .get::<PathParams>()
                            .and_then(|p| p.get(key))
                            .unwrap_or_default()
                            .to_owned()
                    };
                    run(
                        &store,
                        &auth,
                        &req,
                        ReviewRequest {
                            workspace: param("workspace"),
                            page: param("page"),
                            action: Action::Resolve {
                                block: param("block"),
                            },
                        },
                    )
                }
            },
        )
}

//! Failing-first tests for the lake search authorization (Orca item 451, facet 4).
//!
//! The defect they pin: `iotadb::http::router` mounts the three posting search routes
//! (`/<table>/search`, `/<table>/search_prefix`, `/<table>/bm25`) with no caller identity and no
//! authorization decision, so any caller that reaches the router reads any table's corpus. The
//! listener's kleis gate (`iotadb-server/src/face_auth.rs`) authenticates a key but forwards no
//! identity to the handler, and a library embedder has no gate at all.
//!
//! These tests compile against `main` and fail there by construction: on `main` each route
//! answers `200 OK` for a request carrying no identity, and the target design answers `401`
//! before the store is touched. They are deliberately written against the public router only, so
//! they need no API that does not exist yet; the authorized/denied cases (which need the
//! `Caller` extension and a `SearchAuthorizer`) land in the implementation PR named in
//! `docs/design/lake-search-authorization.md`.
//!
//! GATES NOT RUN: no build was possible in this lane (the build box disk read 2,443 MB free at
//! 14:22Z, under box-run's 6,000 MB floor), so nothing here is claimed green. The box seat runs
//! `cargo test -p iotadb --test search_authorization` (and the existing suite) before review.

use std::str::FromStr;

use iotadb::http::{demo_state, router};
use iotadb::http_stack::{oneshot, Method, Request, StatusCode, Uri};

fn get(uri: &str) -> Request {
    Request::new(Method::GET, Uri::from_str(uri).expect("valid uri"))
}

async fn status(request: Request) -> StatusCode {
    let mut app = router(demo_state());
    oneshot(&mut app, request)
        .await
        .expect("the router answers")
        .status()
}

/// T1: with no verified identity on the request, all three search routes refuse.
///
/// On `main` each answers 200 (the demo corpus has a `docs` table), so this is red by
/// construction. The mutation it pins: a route that reads the store before the identity check.
#[tokio::test]
async fn the_three_search_routes_refuse_a_caller_with_no_identity() {
    for uri in [
        "/docs/search?q=quick",
        "/docs/search_prefix?q=qui",
        "/docs/bm25?q=quick",
    ] {
        assert_eq!(
            status(get(uri)).await,
            StatusCode::UNAUTHORIZED,
            "{uri} must refuse a caller with no verified identity"
        );
    }
}

/// T2: a client-supplied identity header is not an identity.
///
/// The identity the routes consume is the `Caller` the verified-key gate inserts as a request
/// extension, never a header, body field or query parameter. A forged header set must read
/// exactly like no header at all: 401, not a widened read. Red on `main` for the same reason as
/// T1 (the route ignores headers AND identity alike today).
#[tokio::test]
async fn a_forged_identity_header_cannot_widen_the_read() {
    let request = get("/docs/search?q=quick")
        .with_header(
            "x-iotadb-tenant",
            iotadb::http_stack::header_value("victim-tenant"),
        )
        .with_header(
            "x-iotadb-principal",
            iotadb::http_stack::header_value("agent-admin"),
        )
        .with_header(
            "x-iotadb-scopes",
            iotadb::http_stack::header_value("iotadb:access,admin"),
        );

    assert_eq!(
        status(request).await,
        StatusCode::UNAUTHORIZED,
        "identity headers are caller-owned and must not authenticate a request"
    );
}

/// T3: an `Authorization: Bearer` header alone is not a verified identity either.
///
/// Verifying the key is the listener gate's job; the route consumes only the `Caller` extension
/// the gate inserted after verification. A router with no gate therefore refuses even a request
/// that carries a bearer string. Red on `main` (200).
#[tokio::test]
async fn a_bearer_header_without_the_gate_is_not_an_identity() {
    let request = get("/docs/bm25?q=quick").with_header(
        "authorization",
        iotadb::http_stack::header_value("Bearer not-verified-here"),
    );

    assert_eq!(
        status(request).await,
        StatusCode::UNAUTHORIZED,
        "the search routes must not treat an unverified bearer string as an identity"
    );
}

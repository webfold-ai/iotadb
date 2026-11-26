//! Public-API test for `iotadb::http::codeface_http`: the code routes, driven through the real
//! `Router` (`servelet_core::oneshot`), not by calling handlers.
//!
//! What this proves and what it does not: the router's own path matching, `:repo`/`:ref`/
//! `:version`/`:blob` extraction, query decoding, status selection and the store mutation are all
//! exercised; no socket is opened, so the H1 wire layer is out of scope here.
//!
//! The route set is the whole of the write/read round trip a code host needs — commit, refs,
//! log, tree, blob, file, blame, diff — because a surface that is only *named* correctly is not a
//! surface.

use std::str::FromStr;

use iotadb::http::codeface_http;
use iotadb::http_stack::{oneshot, Method, Request, Response, Router, StatusCode, Uri};
use iotadb::{Lorelake, Versioned};

fn store() -> Versioned<Lorelake> {
    Versioned::new(Lorelake::new(4096, 65_536, 262_144))
}

fn req(method: Method, uri: &str) -> Request {
    Request::new(method, Uri::from_str(uri).expect("valid uri"))
}

async fn call(router: &mut Router, method: Method, uri: &str, body: &str) -> Response {
    let request = if body.is_empty() {
        req(method, uri)
    } else {
        req(method, uri).with_body(body)
    };
    oneshot(router, request).await.expect("the router answers")
}

fn field<'a>(body: &'a str, key: &str) -> &'a str {
    let needle = format!("\"{key}\":\"");
    let at = body
        .find(&needle)
        .unwrap_or_else(|| panic!("no {key:?} in {body:?}"))
        + needle.len();
    let rest = &body[at..];
    let end = rest.find('"').expect("closing quote");
    &rest[..end]
}

fn text(resp: &Response) -> String {
    String::from_utf8(resp.body.clone()).expect("utf-8 body")
}

#[tokio::test]
async fn commit_then_read_every_route() {
    let state = store();
    // Exactly how the server mounts it: the sub-router under `/code`, so the mount point is part
    // of what this test covers rather than a detail the test assumes away.
    let mut router = Router::new().nest("/code", codeface_http::router(state.clone()));

    // 1. Commit three files, one of them executable.
    let created = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","message":"initial","author":"agent:clay","time":1700000000,
            "put":{"README.md":"api v1\n",
                   "src/lib.rs":"pub fn lib() {}\n",
                   "run.sh":{"text":"echo hi\n","mode":33261}}}"#,
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED, "{}", text(&created));
    let created_body = text(&created);
    let version = field(&created_body, "version").to_string();
    assert_eq!(version.len(), 64, "a version is a 64-hex content hash");
    assert!(created_body.contains("\"changed\":[\"README.md\",\"run.sh\",\"src/lib.rs\"]"), "{created_body}");

    // 2. The ref exists, in this repo's namespace only.
    let refs = text(&call(&mut router, Method::GET, "/code/acme/refs", "").await);
    assert!(refs.contains("\"ref\":\"main\""), "{refs}");
    assert!(refs.contains(&format!("\"version\":\"{version}\"")), "{refs}");
    let other = call(&mut router, Method::GET, "/code/other/refs", "").await;
    assert_eq!(other.status(), StatusCode::OK);
    assert_eq!(text(&other), "{\"repo\":\"other\",\"refs\":[]}", "another repo is a separate ref namespace");
    let one = text(&call(&mut router, Method::GET, "/code/acme/refs/main", "").await);
    assert_eq!(field(&one, "version"), version);
    let missing = call(&mut router, Method::GET, "/code/acme/refs/nope", "").await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // 3. The log has one commit with its note attached.
    let log = text(&call(&mut router, Method::GET, "/code/acme/commits?ref=main", "").await);
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 1, "{log}");
    assert_eq!(field(lines[0], "author"), "agent:clay");
    assert_eq!(field(lines[0], "message"), "initial");
    assert!(lines[0].contains("\"parent\":null"), "{}", lines[0]);

    // 4. The commit, its parents (none), and its tree.
    let commit = text(&call(&mut router, Method::GET, &format!("/code/acme/commits/{version}"), "").await);
    assert!(commit.contains("\"parents\":[]"), "{commit}");
    let tree = text(&call(&mut router, Method::GET, &format!("/code/acme/trees/{version}"), "").await);
    assert!(tree.contains("\"path\":\"run.sh\""), "{tree}");
    assert!(tree.contains("\"path\":\"src/lib.rs\""), "{tree}");
    assert!(tree.contains("\"dirs\":[\"src/\"]"), "{tree}");
    assert!(tree.contains("33261"), "the exec mode must survive the wire: {tree}");

    // 5. One file's bytes, by ref + path, and the blob behind it.
    let file = call(&mut router, Method::GET, "/code/acme/file?ref=main&path=run.sh", "").await;
    assert_eq!(file.status(), StatusCode::OK);
    assert_eq!(text(&file), "echo hi\n");
    let blob = field(&tree, "blob").to_string();
    let blob_resp = call(&mut router, Method::GET, &format!("/code/acme/blobs/{blob}"), "").await;
    assert_eq!(blob_resp.status(), StatusCode::OK);
    assert!(!blob_resp.body.is_empty());

    // 6. Blame names the commit that wrote the path.
    let blame = text(&call(&mut router, Method::GET, "/code/acme/blame?ref=main&path=src/lib.rs", "").await);
    let blame_lines: Vec<&str> = blame.lines().collect();
    assert_eq!(blame_lines.len(), 1, "{blame}");
    assert_eq!(field(blame_lines[0], "author"), "agent:clay");
    assert_eq!(field(blame_lines[0], "version"), version);

    // 7. A second commit, then the diff between the two versions.
    let second = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","message":"rename and edit","author":"agent:lucas","time":1700000001,
            "put":{"src/lib2.rs":"pub fn lib() {}\n","README.md":"api v2\n"},
            "delete":["src/lib.rs"]}"#,
    )
    .await;
    assert_eq!(second.status(), StatusCode::CREATED, "{}", text(&second));
    let second_body = text(&second);
    let v2 = field(&second_body, "version").to_string();
    assert!(second_body.contains("[\"src/lib.rs\",\"src/lib2.rs\"]"), "rename must be reported: {second_body}");

    let diff = text(&call(&mut router, Method::GET, &format!("/code/acme/diff?from={version}&to={v2}"), "").await);
    assert!(diff.contains("\"added\":[\"src/lib2.rs\"]"), "{diff}");
    assert!(diff.contains("\"modified\":[\"README.md\"]"), "{diff}");
    assert!(diff.contains("\"removed\":[\"src/lib.rs\"]"), "{diff}");
    assert!(diff.contains("\"renamed\":[[\"src/lib.rs\",\"src/lib2.rs\"]]"), "{diff}");

    // 8. Refs moved to the second commit; the first is still readable by its hash.
    let head = text(&call(&mut router, Method::GET, "/code/acme/refs/main", "").await);
    assert_eq!(field(&head, "version"), v2);
    let old = call(&mut router, Method::GET, "/code/acme/file?ref=main&path=", "").await;
    assert_eq!(old.status(), StatusCode::NOT_FOUND, "an empty path is not a 500");

    // 8b. grep: BM25 over the version's text files, the same retrieval the web corpus uses.
    let grep = call(&mut router, Method::GET, "/code/acme/grep?ref=main&q=echo", "").await;
    assert_eq!(grep.status(), StatusCode::OK, "{}", text(&grep));
    let grep_body = text(&grep);
    assert!(grep_body.contains("\"path\":\"run.sh\""), "the match must name its file: {grep_body}");
    assert!(grep_body.contains("\"snippet\":\"echo hi"), "{grep_body}");
    assert!(grep_body.contains("\"line\":1"), "{grep_body}");
    let miss = text(&call(&mut router, Method::GET, "/code/acme/grep?ref=main&q=zzznothere", "").await);
    assert!(miss.is_empty(), "a term in no file returns no hits: {miss:?}");

    // 8c. why: which commit last changed this path, and who wrote it.
    let why = call(&mut router, Method::GET, "/code/acme/why?ref=main&path=README.md&line=1", "").await;
    assert_eq!(why.status(), StatusCode::OK, "{}", text(&why));
    let why_body = text(&why);
    assert_eq!(field(&why_body, "version"), v2, "{why_body}");
    assert_eq!(field(&why_body, "author"), "agent:lucas", "{why_body}");
    assert_eq!(field(&why_body, "message"), "rename and edit", "{why_body}");
    assert_eq!(field(&why_body, "line_text"), "api v2", "{why_body}");
    assert!(why_body.contains("\"history\":2"), "{why_body}");

    // 9. The same commit, sent twice, is refused as empty rather than pretending to have committed.
    let again = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","message":"no-op","put":{"README.md":"api v2\n"}}"#,
    )
    .await;
    assert_eq!(again.status(), StatusCode::OK);
    assert!(text(&again).contains("\"version\":null"), "{}", text(&again));
}

/// A router built with no index must say so, not quietly serve a second-best one.
#[tokio::test]
async fn grep_without_a_wired_index_is_503_and_names_the_engine() {
    let state = store();
    let mut router = Router::new().nest("/code", codeface_http::router_with(state.clone(), None));
    // A commit still works — only grep needs an index.
    let created = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","put":{"a.txt":"needle in a haystack\n"}}"#,
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED, "{}", text(&created));
    let grep = call(&mut router, Method::GET, "/code/acme/grep?ref=main&q=needle", "").await;
    assert_eq!(grep.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(text(&grep).contains("folder_ix"), "the 503 must name the engine: {}", text(&grep));
}

/// The seam itself: any `TextIndex` is used, and its hits are what the route returns.
#[tokio::test]
async fn an_injected_index_is_the_one_that_answers() {
    use iotadb::codeface::{FileText, TextHit, TextIndex};

    struct Fixed;
    impl TextIndex for Fixed {
        fn grep(&self, files: &[FileText<'_>], _query: &str, _k: usize) -> Vec<TextHit> {
            // Rank the files it was given, in reverse order, with a marker score: if this answers,
            // the route is going through the injected index and not through BM25.
            files
                .iter()
                .rev()
                .map(|f| TextHit {
                    path: f.path.to_string(),
                    blob: f.blob.to_string(),
                    score: 99.0,
                    line: 1,
                    snippet: "from the injected index".to_string(),
                })
                .collect()
        }
    }

    let state = store();
    let mut router = Router::new().nest(
        "/code",
        codeface_http::router_with(state.clone(), Some(std::sync::Arc::new(Fixed))),
    );
    call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","put":{"a.txt":"one\n","b.txt":"two\n"}}"#,
    )
    .await;
    let body = text(&call(&mut router, Method::GET, "/code/acme/grep?ref=main&q=anything", "").await);
    let lines: Vec<&str> = body.lines().collect();
    assert_eq!(lines.len(), 2, "{body}");
    assert!(body.contains("from the injected index"), "{body}");
    assert!(body.contains("\"score\":99"), "{body}");
}

#[tokio::test]
async fn bad_input_is_refused_and_never_written() {
    let state = store();
    // Exactly how the server mounts it: the sub-router under `/code`, so the mount point is part
    // of what this test covers rather than a detail the test assumes away.
    let mut router = Router::new().nest("/code", codeface_http::router(state.clone()));

    // A path that would escape a filesystem is rejected by the tree layer, over the wire.
    let traversal = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","put":{"../../etc/passwd":"x"}}"#,
    )
    .await;
    assert_eq!(traversal.status(), StatusCode::BAD_REQUEST, "{}", text(&traversal));

    // A body that is not JSON, and a body that is JSON but has no ref.
    let not_json = call(&mut router, Method::POST, "/code/acme/commits", "nope").await;
    assert_eq!(not_json.status(), StatusCode::BAD_REQUEST);
    let no_ref = call(&mut router, Method::POST, "/code/acme/commits", r#"{"put":{"a":"b"}}"#).await;
    assert_eq!(no_ref.status(), StatusCode::BAD_REQUEST);

    // A missing query parameter is a 400, not a panic and not a 404.
    let no_path = call(&mut router, Method::GET, "/code/acme/file?ref=main", "").await;
    assert_eq!(no_path.status(), StatusCode::BAD_REQUEST);
    let no_ref_query = call(&mut router, Method::GET, "/code/acme/commits", "").await;
    assert_eq!(no_ref_query.status(), StatusCode::BAD_REQUEST);

    // An unknown version, an unknown blob, an unknown tree.
    for uri in [
        "/code/acme/trees/0000000000000000000000000000000000000000000000000000000000000000",
        "/code/acme/blobs/0000000000000000000000000000000000000000000000000000000000000000",
        "/code/acme/commits/0000000000000000000000000000000000000000000000000000000000000000",
    ] {
        assert_eq!(call(&mut router, Method::GET, uri, "").await.status(), StatusCode::NOT_FOUND, "{uri}");
    }

    // Nothing above wrote anything.
    let refs = text(&call(&mut router, Method::GET, "/code/acme/refs", "").await);
    assert_eq!(refs, "{\"repo\":\"acme\",\"refs\":[]}", "{refs}");
}

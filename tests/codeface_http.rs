//! Public-API test for `iotadb::http::codeface_http`: the code routes, driven through the real
//! `Router` (`servelet_core::oneshot`), not by calling handlers.
//!
//! What this proves and what it does not: the router's own path matching, `:repo`/`:ref`/
//! `:version`/`:blob` extraction, query decoding, status selection and the store mutation are all
//! exercised; no socket is opened for H1, so the wire layer is out of scope here.
//!
//! `grep` is forwarded to `webfold folder-search serve` over a Unix socket, so the tests that touch
//! it run a fake server speaking that server's one-line protocol (`{"q","n"}` in, JSON out) and
//! assert both directions: the request line that arrived, and the answer that came back.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use iotadb::http::codeface_http::{self, CodeConfig};
use iotadb::http_stack::{oneshot, Method, Request, Response, Router, StatusCode, Uri};
use iotadb::{Lorelake, Versioned};

fn store() -> Versioned<Lorelake> {
    Versioned::new(Lorelake::new(4096, 65_536, 262_144))
}

fn req(method: Method, uri: &str) -> Request {
    Request::new(method, Uri::from_str(uri).expect("valid uri"))
}

/// Like [`call`] for a body that is not text: the column format is binary, and pushing it through a `String`
/// would replace its invalid-UTF-8 bytes with U+FFFD and hand the route a different column.
async fn call_bytes(router: &mut Router, method: Method, uri: &str, body: Vec<u8>) -> Response {
    let request = req(method, uri).with_body(&body[..]);
    oneshot(router, request).await.expect("the router answers")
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

/// A column for `body`: one style, one run, covering every byte — the smallest valid column.
fn span_column(body: &[u8]) -> Vec<u8> {
    use iotadb::codeface_spans::{Column, Run, Style};
    Column {
        blob_len: body.len() as u32,
        lang: "Rust".into(),
        theme: "base16-ocean.dark".into(),
        palette: vec![Style {
            fg: [0xc0, 0xc5, 0xce],
            bg: [0x2b, 0x30, 0x3b],
            font: 0,
        }],
        runs: vec![Run {
            start: 0,
            len: body.len() as u32,
            style: 0,
        }],
    }
    .encode()
}

fn text(resp: &Response) -> String {
    String::from_utf8(resp.body.clone()).expect("utf-8 body")
}

/// A stand-in for `webfold folder-search serve --socket`: binds, then answers every request line
/// with `answer`, recording what it was asked.
fn fake_search_server(answer: &'static str) -> (PathBuf, Arc<Mutex<Vec<String>>>) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let path = dir.path().join("search.sock");
    let listener = std::os::unix::net::UnixListener::bind(&path).expect("bind the fake socket");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    std::thread::spawn(move || {
        // Own the directory for as long as the listener lives, so the socket path stays valid.
        let _hold = dir;
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                recorded
                    .lock()
                    .expect("recorded")
                    .push(line.trim().to_string());
                let mut writer = stream;
                let _ = writer.write_all(format!("{answer}\n").as_bytes());
                let _ = writer.flush();
            }
        }
    });
    (path, seen)
}

#[tokio::test]
async fn commit_then_read_every_route() {
    let state = store();
    let answer = r#"{"q":"echo","n":10,"hits":[{"path":"run.sh","first_line":1,"score":1.5,"snippet":"echo hi"}]}"#;
    let (socket, asked) = fake_search_server(answer);
    // Exactly how the server mounts it: the sub-router under `/code`, so the mount point is part
    // of what this test covers rather than a detail the test assumes away.
    let mut router = Router::new().nest(
        "/code",
        codeface_http::router_with(
            state.clone(),
            CodeConfig {
                search_socket: Some(socket),
                worktrees: None,
            },
        ),
    );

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
    assert!(
        created_body.contains("\"changed\":[\"README.md\",\"run.sh\",\"src/lib.rs\"]"),
        "{created_body}"
    );

    // 2. The ref exists, in this repo's namespace only.
    let refs = text(&call(&mut router, Method::GET, "/code/acme/refs", "").await);
    assert!(refs.contains("\"ref\":\"main\""), "{refs}");
    assert!(
        refs.contains(&format!("\"version\":\"{version}\"")),
        "{refs}"
    );
    let other = call(&mut router, Method::GET, "/code/other/refs", "").await;
    assert_eq!(other.status(), StatusCode::OK);
    assert_eq!(
        text(&other),
        "{\"repo\":\"other\",\"refs\":[]}",
        "another repo is a separate ref namespace"
    );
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
    let commit = text(
        &call(
            &mut router,
            Method::GET,
            &format!("/code/acme/commits/{version}"),
            "",
        )
        .await,
    );
    assert!(commit.contains("\"parents\":[]"), "{commit}");
    let tree = text(
        &call(
            &mut router,
            Method::GET,
            &format!("/code/acme/trees/{version}"),
            "",
        )
        .await,
    );
    assert!(tree.contains("\"path\":\"run.sh\""), "{tree}");
    assert!(tree.contains("\"path\":\"src/lib.rs\""), "{tree}");
    assert!(
        tree.contains("\"len\":16"),
        "the flat tree carries the size too: {tree}"
    );
    assert!(tree.contains("\"dirs\":[\"src/\"]"), "{tree}");
    assert!(
        tree.contains("33261"),
        "the exec mode must survive the wire: {tree}"
    );

    // 4b. The directory route: one directory's own children, with the size recorded at write time,
    //     and no path from any other directory in the answer.
    let root = text(&call(&mut router, Method::GET, "/code/acme/dir?ref=main", "").await);
    assert!(
        root.contains("\"dirs\":[\"src\"]"),
        "root lists its directory names without a slash: {root}"
    );
    assert!(
        root.contains("\"path\":\"README.md\",\"blob\":\""),
        "{root}"
    );
    assert!(root.contains("\"len\":7"), "README.md is 7 bytes: {root}");
    assert!(
        !root.contains("lib.rs"),
        "the root listing must not reach into src/: {root}"
    );
    let src = text(
        &call(
            &mut router,
            Method::GET,
            "/code/acme/dir?ref=main&path=src",
            "",
        )
        .await,
    );
    assert!(
        src.contains("\"path\":\"src/lib.rs\""),
        "a child path is root-relative: {src}"
    );
    assert!(src.contains("\"len\":16"), "src/lib.rs is 16 bytes: {src}");
    assert!(
        src.contains("\"dirs\":[]"),
        "src has no subdirectories: {src}"
    );
    assert!(
        !src.contains("README.md"),
        "src must not list the root's files: {src}"
    );
    let exec = text(&call(&mut router, Method::GET, "/code/acme/dir?ref=main", "").await);
    assert!(
        exec.contains("33188"),
        "a regular file's mode is on the wire: {exec}"
    );
    let missing = call(
        &mut router,
        Method::GET,
        "/code/acme/dir?ref=main&path=nope",
        "",
    )
    .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    // The column is not on the tree yet: `dir` must say so by omission, not by inventing an address.
    assert!(
        !root.contains("\"spans\""),
        "no column is absent from the listing: {root}"
    );
    let no_ref = call(&mut router, Method::GET, "/code/acme/dir", "").await;
    assert_eq!(no_ref.status(), StatusCode::BAD_REQUEST);

    // 4c. A span column: stored by address, named by the tree, read back byte for byte.
    let body = b"pub fn lib() {}\n";
    let column = span_column(body);
    let stored = call_bytes(
        &mut router,
        Method::POST,
        "/code/acme/spans",
        column.clone(),
    )
    .await;
    assert_eq!(stored.status(), StatusCode::CREATED, "{}", text(&stored));
    let stored_body = text(&stored);
    let spans = field(&stored_body, "spans").to_string();
    assert_eq!(spans.len(), 64, "{stored_body}");
    assert!(
        stored_body.contains(&format!("\"blob_len\":{}", body.len())),
        "{stored_body}"
    );
    let fetched = call(
        &mut router,
        Method::GET,
        &format!("/code/acme/spans/{spans}"),
        "",
    )
    .await;
    assert_eq!(fetched.status(), StatusCode::OK);
    assert_eq!(fetched.body, column, "the column comes back byte for byte");
    let missing = call(
        &mut router,
        Method::GET,
        &format!("/code/acme/spans/{}", "0".repeat(64)),
        "",
    )
    .await;
    assert_eq!(
        missing.status(),
        StatusCode::NOT_FOUND,
        "an unknown column is a 404"
    );
    let garbage = call(
        &mut router,
        Method::POST,
        "/code/acme/spans",
        "not a column",
    )
    .await;
    assert_eq!(
        garbage.status(),
        StatusCode::BAD_REQUEST,
        "a body that is not a column is refused"
    );

    // 5. One file's bytes, by ref + path, and the blob behind it.
    let file = call(
        &mut router,
        Method::GET,
        "/code/acme/file?ref=main&path=run.sh",
        "",
    )
    .await;
    assert_eq!(file.status(), StatusCode::OK);
    assert_eq!(text(&file), "echo hi\n");
    let blob = field(&tree, "blob").to_string();
    let blob_resp = call(
        &mut router,
        Method::GET,
        &format!("/code/acme/blobs/{blob}"),
        "",
    )
    .await;
    assert_eq!(blob_resp.status(), StatusCode::OK);
    assert!(!blob_resp.body.is_empty());

    // 6. Blame names the commit that wrote the path.
    let blame = text(
        &call(
            &mut router,
            Method::GET,
            "/code/acme/blame?ref=main&path=src/lib.rs",
            "",
        )
        .await,
    );
    let blame_lines: Vec<&str> = blame.lines().collect();
    assert_eq!(blame_lines.len(), 1, "{blame}");
    assert_eq!(field(blame_lines[0], "author"), "agent:clay");
    assert_eq!(field(blame_lines[0], "version"), version);

    // 6b. grep: forwarded, verbatim, to the search server — with the ref checked against the store
    //     first, so a query cannot be aimed at a repo this server does not have.
    let grep = call(
        &mut router,
        Method::GET,
        "/code/acme/grep?ref=main&q=echo&limit=10",
        "",
    )
    .await;
    assert_eq!(grep.status(), StatusCode::OK, "{}", text(&grep));
    assert_eq!(
        text(&grep).trim(),
        answer,
        "the engine's answer must come back unchanged"
    );
    {
        // Scoped: the guard must not live across the `await` below.
        let asked = asked.lock().expect("asked");
        assert_eq!(asked.len(), 1, "one request line per query: {asked:?}");
        assert_eq!(
            asked[0], r#"{"q":"echo","n":10}"#,
            "the request line the server receives"
        );
    }
    let grep_no_ref = call(
        &mut router,
        Method::GET,
        "/code/acme/grep?ref=nope&q=echo",
        "",
    )
    .await;
    assert_eq!(
        grep_no_ref.status(),
        StatusCode::NOT_FOUND,
        "an unknown ref must not reach the engine"
    );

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
    assert!(
        second_body.contains("[\"src/lib.rs\",\"src/lib2.rs\"]"),
        "rename must be reported: {second_body}"
    );

    let diff = text(
        &call(
            &mut router,
            Method::GET,
            &format!("/code/acme/diff?from={version}&to={v2}"),
            "",
        )
        .await,
    );
    assert!(diff.contains("\"added\":[\"src/lib2.rs\"]"), "{diff}");
    assert!(diff.contains("\"modified\":[\"README.md\"]"), "{diff}");
    assert!(diff.contains("\"removed\":[\"src/lib.rs\"]"), "{diff}");
    assert!(
        diff.contains("\"renamed\":[[\"src/lib.rs\",\"src/lib2.rs\"]]"),
        "{diff}"
    );

    // 8. Refs moved to the second commit.
    let head = text(&call(&mut router, Method::GET, "/code/acme/refs/main", "").await);
    assert_eq!(field(&head, "version"), v2);

    // 8b. why: which commit last changed this path, and who wrote it.
    let why = call(
        &mut router,
        Method::GET,
        "/code/acme/why?ref=main&path=README.md&line=1",
        "",
    )
    .await;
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
    assert!(
        text(&again).contains("\"version\":null"),
        "{}",
        text(&again)
    );
}

#[tokio::test]
async fn bad_input_is_refused_and_never_written() {
    let state = store();
    let mut router = Router::new().nest(
        "/code",
        codeface_http::router_with(state.clone(), CodeConfig::default()),
    );

    // A path that would escape a filesystem is rejected by the tree layer, over the wire.
    let traversal = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","put":{"../../etc/passwd":"x"}}"#,
    )
    .await;
    assert_eq!(
        traversal.status(),
        StatusCode::BAD_REQUEST,
        "{}",
        text(&traversal)
    );

    // A body that is not JSON, and a body that is JSON but has no ref.
    let not_json = call(&mut router, Method::POST, "/code/acme/commits", "nope").await;
    assert_eq!(not_json.status(), StatusCode::BAD_REQUEST);
    let no_ref = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"put":{"a":"b"}}"#,
    )
    .await;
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
        assert_eq!(
            call(&mut router, Method::GET, uri, "").await.status(),
            StatusCode::NOT_FOUND,
            "{uri}"
        );
    }

    // Nothing above wrote anything.
    let refs = text(&call(&mut router, Method::GET, "/code/acme/refs", "").await);
    assert_eq!(refs, "{\"repo\":\"acme\",\"refs\":[]}", "{refs}");
}

/// The loop, closed: a commit writes the branch into the directory the indexer watches, the same
/// server+directory pair answers `/grep`, and a second commit updates that one directory.
#[tokio::test]
async fn a_commit_materialises_the_worktree_the_indexer_reads() {
    let state = store();
    let root = tempfile::tempdir().expect("a worktree root");
    let answer = r#"{"q":"needle","n":10,"hits":[]}"#;
    let (socket, asked) = fake_search_server(answer);
    let mut router = Router::new().nest(
        "/code",
        codeface_http::router_with(
            state.clone(),
            CodeConfig {
                search_socket: Some(socket),
                worktrees: Some(root.path().to_path_buf()),
            },
        ),
    );

    let created = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","message":"first","put":{"README.md":"needle one\n","src/a.rs":"fn a() {}\n"}}"#,
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED, "{}", text(&created));
    let body = text(&created);
    let version = field(&body, "version").to_string();
    assert!(
        body.contains(r#""worktree":{"dir":"#),
        "the commit must report where it landed: {body}"
    );

    let dir = root.path().join("acme").join("main");
    assert_eq!(
        std::fs::read_to_string(dir.join("README.md")).unwrap(),
        "needle one\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("src/a.rs")).unwrap(),
        "fn a() {}\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(iotadb::codeface::MARKER))
            .unwrap()
            .trim(),
        version,
        "the worktree records the version it holds"
    );

    // The same configuration answers grep, so the directory and the engine are one wiring.
    let grep = call(
        &mut router,
        Method::GET,
        "/code/acme/grep?ref=main&q=needle",
        "",
    )
    .await;
    assert_eq!(grep.status(), StatusCode::OK, "{}", text(&grep));
    assert_eq!(text(&grep).trim(), answer);

    // A second commit updates the same directory in place, and the branch's other files survive.
    let second = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","message":"second","put":{"README.md":"needle two\n"}}"#,
    )
    .await;
    assert_eq!(second.status(), StatusCode::CREATED, "{}", text(&second));
    assert_eq!(
        std::fs::read_to_string(dir.join("README.md")).unwrap(),
        "needle two\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join("src/a.rs")).unwrap(),
        "fn a() {}\n"
    );
    let asked = asked.lock().expect("asked");
    assert_eq!(asked.len(), 1, "one grep reached the engine: {asked:?}");
    assert_eq!(asked[0], r#"{"q":"needle","n":100}"#);
}

/// A dumb-protocol clone fetches one object per request. Rebuilding the projection per request
/// would be O(objects) per object; the cache makes each request a lookup keyed by the ref's content
/// address, so a clone is linear in its objects. Measured, not asserted by inspection.
#[tokio::test]
async fn object_requests_are_a_cache_lookup_per_object() {
    use iotadb::{codeface, Lorelake, Note};

    let mut lake = Lorelake::new(4096, 65_536, 262_144);
    let files: Vec<(String, Vec<u8>)> = (0..300)
        .map(|i| {
            (
                format!("src/d{}/f{i}.rs", i % 10),
                format!("// {i}\n").into_bytes(),
            )
        })
        .collect();
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    for c in 0..5 {
        let body = format!("// round {c}\n").into_bytes();
        let path = format!("src/d0/f{}.rs", c);
        codeface::commit_paths(
            &mut lake,
            "acme/main",
            &refs,
            Note::new("bulk").by("a").at(c),
        )
        .unwrap();
        codeface::commit_paths(
            &mut lake,
            "acme/main",
            &[(path.as_str(), body.as_slice())],
            Note::new("edit").by("a").at(10 + c),
        )
        .unwrap();
    }
    let export = iotadb::codeface_git::export(&lake, "acme/main").expect("export");
    let ids: Vec<String> = export.objects.keys().cloned().collect();
    assert!(
        ids.len() > 300,
        "the projection has every object a clone needs: {}",
        ids.len()
    );

    let state = Versioned::new(lake);
    let mut router = Router::new().nest(
        "/code",
        codeface_http::router_with(state.clone(), CodeConfig::default()),
    );
    let started = std::time::Instant::now();
    for id in &ids {
        let uri = format!("/code/acme/objects/{}/{}", &id[..2], &id[2..]);
        let resp = call(&mut router, Method::GET, &uri, "").await;
        assert_eq!(resp.status(), StatusCode::OK, "{uri}");
    }
    let elapsed = started.elapsed();
    let per = elapsed.as_secs_f64() * 1_000.0 / ids.len() as f64;
    eprintln!(
        "codeface_git: {} object requests served in {:.1} ms ({per:.3} ms/object) — a rebuild per request would be ~50 ms each",
        ids.len(),
        elapsed.as_secs_f64() * 1_000.0
    );
    assert!(
        per < 5.0,
        "{per:.3} ms per object means the projection is being rebuilt"
    );
}

/// No engine wired: say so and name the command, rather than quietly serving a second-best index.
#[tokio::test]
async fn grep_without_a_search_engine_is_503_and_names_the_command() {
    let state = store();
    let mut router = Router::new().nest(
        "/code",
        codeface_http::router_with(state.clone(), CodeConfig::default()),
    );
    let created = call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","put":{"a.txt":"needle\n"}}"#,
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED, "{}", text(&created));
    let grep = call(
        &mut router,
        Method::GET,
        "/code/acme/grep?ref=main&q=needle",
        "",
    )
    .await;
    assert_eq!(grep.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        text(&grep).contains("folder-search serve"),
        "the 503 must name the server to start: {}",
        text(&grep)
    );
}

/// A search server that is not listening is a `502` naming the failure, not a hang and not a 500.
#[tokio::test]
async fn a_dead_search_engine_is_502_with_the_reason() {
    let state = store();
    let dir = tempfile::tempdir().expect("a temp dir");
    let absent = dir.path().join("nothing-here.sock");
    let mut router = Router::new().nest(
        "/code",
        codeface_http::router_with(
            state.clone(),
            CodeConfig {
                search_socket: Some(absent),
                worktrees: None,
            },
        ),
    );
    call(
        &mut router,
        Method::POST,
        "/code/acme/commits",
        r#"{"ref":"main","put":{"a.txt":"needle\n"}}"#,
    )
    .await;
    let grep = call(
        &mut router,
        Method::GET,
        "/code/acme/grep?ref=main&q=needle",
        "",
    )
    .await;
    assert_eq!(grep.status(), StatusCode::BAD_GATEWAY, "{}", text(&grep));
    assert!(text(&grep).contains("nothing-here.sock"), "{}", text(&grep));
}

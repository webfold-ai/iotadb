//! The client-facing proof: a **real `git` binary** clones from the store over git's dumb HTTP
//! protocol, and gets the right content and history back.
//!
//! Everything else in this repository tests the library against itself. This test refuses that
//! shortcut: the client is `git`, the transport is H1 over a real loopback socket, and the
//! assertions are what a user would see in a working tree. If the object encoding is wrong by one
//! byte — tree sort order, the zlib stream, a missing parent commit — `git clone` fails and this
//! test fails with git's own error.

use std::process::Command;
use std::time::{Duration, Instant};

use iotadb::http::codeface_http;
use iotadb::http_stack::{oneshot, serve, Method, Request, Router, StatusCode};
use iotadb::{codeface, Lorelake, Note, Versioned};

fn note(message: &str, author: &str, at: i64) -> Note {
    Note::new(message).by(author).at(at)
}

fn run_git(args: &[&str]) -> std::process::Output {
    Command::new("git")
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs")
}

/// The spawned server is ready when a TCP connection is accepted; `serve` binds before it accepts,
/// so a successful connect is the signal.
async fn wait_for_port(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the test server never accepted a connection on port {port}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_clone_gets_the_repository() {
    // 1. Build a small repository through the public codeface API: two commits on `main`, and a
    //    second branch so `info/refs` has more than one line.
    let mut lake = Lorelake::new(4096, 65_536, 262_144);
    codeface::commit_paths(
        &mut lake,
        "acme/main",
        &[
            ("README.md", b"hello from the store\n"),
            ("src/lib.rs", b"pub fn lib() {}\n"),
            ("src/nested/deep.txt", b"nested\n"),
        ],
        note("initial", "agent:clay", 1_700_000_000),
    )
    .unwrap()
    .unwrap();
    let first = lake.resolve_ref("acme/main").unwrap();
    assert!(lake.fork_ref("acme/topic", &first));
    codeface::commit_paths(
        &mut lake,
        "acme/main",
        &[("README.md", b"hello again\n")],
        note("second", "agent:lucas", 1_700_000_100),
    )
    .unwrap()
    .unwrap();
    codeface::commit_paths(
        &mut lake,
        "acme/topic",
        &[("TOPIC.md", b"on a branch\n")],
        note("topic work", "agent:kia", 1_700_000_200),
    )
    .unwrap()
    .unwrap();
    let state = Versioned::new(lake);

    // 2. Serve it the way the server does: the code routes nested at `/code` over a real socket.
    let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    let router = Router::new().nest("/code", codeface_http::router(state.clone()));
    let server = tokio::spawn(async move {
        let _ = serve(("127.0.0.1", port), router).await;
    });
    wait_for_port(port).await;

    let work = tempfile::tempdir().expect("a temp dir");
    let url_path = "/code/acme";
    let url = format!("http://127.0.0.1:{port}{url_path}");
    let dest = work.path().join("acme");
    let dest_str = dest.to_str().unwrap().to_string();

    // 2b. `info/refs` must name both branches before git is asked to clone, so a failure here is
    //     reported as this test's own assertion rather than as an empty clone.
    let mut probe_router = Router::new().nest("/code", codeface_http::router(state.clone()));
    let refs_req = Request::new(
        Method::GET,
        format!("{url_path}/info/refs").parse().unwrap(),
    );
    let refs = oneshot(&mut probe_router, refs_req)
        .await
        .expect("the router answers");
    let refs_body = String::from_utf8_lossy(&refs.body).to_string();
    assert_eq!(refs.status(), StatusCode::OK);
    assert_eq!(
        refs_body.lines().count(),
        2,
        "info/refs must list both branches: {refs_body:?}"
    );
    assert!(refs_body.contains("\trefs/heads/main\n"), "{refs_body:?}");

    // 3. A real clone, then a real working tree.
    let clone = run_git(&["clone", "--quiet", &url, &dest_str]);
    assert!(
        clone.status.success(),
        "git clone failed:\n{}",
        String::from_utf8_lossy(&clone.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("README.md")).unwrap(),
        "hello again\n",
        "the working tree must hold the latest commit's content"
    );
    assert_eq!(
        std::fs::read_to_string(dest.join("src/nested/deep.txt")).unwrap(),
        "nested\n",
        "a nested tree object must round-trip"
    );

    let log = run_git(&["-C", &dest_str, "log", "--format=%s|%an"]);
    assert!(
        log.status.success(),
        "git log failed:\n{}",
        String::from_utf8_lossy(&log.stderr)
    );
    let log = String::from_utf8_lossy(&log.stdout).to_string();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "two commits should be in the history: {log}"
    );
    assert_eq!(lines[0], "second|agent:lucas");
    assert_eq!(lines[1], "initial|agent:clay");

    let branches = run_git(&["-C", &dest_str, "branch", "-r"]);
    let branches = String::from_utf8_lossy(&branches.stdout).to_string();
    assert!(
        branches.contains("origin/topic"),
        "the second ref must be cloned too: {branches}"
    );

    // 4. fsck: every object reachable, every id matching its content. This is where a wrong tree
    //    sort, a bad zlib stream or a missing parent commit surfaces as a hard error rather than a
    //    silent difference.
    let fsck = run_git(&["-C", &dest_str, "fsck", "--strict"]);
    assert!(
        fsck.status.success(),
        "git fsck --strict rejected the objects:\n{}",
        String::from_utf8_lossy(&fsck.stderr)
    );

    // 5. The projection's size, as evidence: every object a clone of this ref needs.
    let pinned = state.pin().await;
    let export = iotadb::codeface_git::export(&pinned, "acme/main").expect("acme/main exports");
    eprintln!(
        "codeface_git: {} git objects for acme/main (2 commits, 3 blobs, 3 trees), head {}",
        export.objects.len(),
        export.head
    );
    assert!(
        export.objects.len() >= 8,
        "the closure must include every commit, tree and blob"
    );

    server.abort();
}

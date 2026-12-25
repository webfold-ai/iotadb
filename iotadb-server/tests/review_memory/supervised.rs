//! The operator holds only the parent socket. All viewer calls use normal HTTP.
use super::*;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;

const REPO: &str = "github.com/example/app";
const VIEWER: &str = "/review/v1/viewer";
const LIVE: &str = "/oxynote/v1/w/p/live";

struct Supervisor(BufReader<UnixStream>);

impl Supervisor {
    async fn start(w: &Workspace) -> (Server, Self) {
        let (parent, child) = UnixStream::pair().unwrap();
        parent
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut cmd = w.command(true);
        cmd.env("IOTADB_REVIEW_CONTROL", "socketpair")
            .stdin(Stdio::from(OwnedFd::from(child)));
        (w.launch(cmd).await, Self(BufReader::new(parent)))
    }

    fn expect(&mut self, cmd: Value, error: Option<&str>) {
        writeln!(self.0.get_mut(), "{cmd}").unwrap();
        let mut reply = String::new();
        self.0.read_line(&mut reply).unwrap();
        let expected = match error {
            Some(kind) => json!({"ok":false,"error":kind}),
            None => json!({"ok":true}),
        };
        assert_eq!(serde_json::from_str::<Value>(&reply).unwrap(), expected);
    }
}

fn bind(account: &str, id: &str) -> Value {
    json!({"op":"bind","tenant":"alpha","account":account,"nexus_user_id":id})
}

fn read(op: &str) -> Value {
    if op.ends_with("repo_read") {
        json!({"op":op,"tenant":"alpha","account":"editor","repo":REPO})
    } else {
        json!({"op":op,"tenant":"alpha","account":"editor","workspace":"w","page":"p"})
    }
}

fn refused(cmd: &mut Command, message: &str) {
    let mut child = cmd.stderr(Stdio::piped()).spawn().unwrap();
    for _ in 0..200 {
        if child.try_wait().unwrap().is_some() {
            let output = child.wait_with_output().unwrap();
            assert_eq!(output.status.code(), Some(2));
            assert!(String::from_utf8_lossy(&output.stderr).contains(message));
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
    panic!("expected refusal before serving");
}

#[test]
fn control_refuses_invalid_mode_and_non_socket_input() {
    let w = Workspace::new(REPO);
    for mode in ["", "yes", "socketpair"] {
        let mut cmd = w.command(true);
        cmd.env("IOTADB_REVIEW_CONTROL", mode).stdin(Stdio::null());
        refused(&mut cmd, "review control refused");
    }
}

#[test]
fn only_the_owner_of_the_disposable_store_can_supervise() {
    use std::os::unix::fs::{chown, MetadataExt};
    let w = Workspace::new(REPO);
    let dir = w.dir.join("auth");
    let uid = dir.metadata().unwrap().uid();
    // An ordinary unprivileged test runner cannot assign a second UID.
    if let Err(e) = chown(&dir, Some(uid ^ 1), None) {
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied);
        eprintln!("fixture cannot change directory owner, peer check skipped");
        return;
    }
    let (_parent, child) = UnixStream::pair().unwrap();
    let mut cmd = w.command(true);
    cmd.env("IOTADB_REVIEW_CONTROL", "socketpair")
        .stdin(Stdio::from(OwnedFd::from(child)));
    refused(&mut cmd, "supervisor must own");
}

#[tokio::test]
async fn a_broken_control_frame_never_provisions_a_viewer() {
    let w = Workspace::new(REPO);
    let mut keys = CredentialStore::open(w.dir.join("auth")).unwrap();
    for member in ["nexus:nx-105", "nexus:nx-106"] {
        keys.rel_write("alpha", "user:viewer", "review_nexus", member)
            .unwrap();
    }
    keys.rel_write(
        "alpha",
        "user:stranger",
        "review_nexus",
        "group:team#member",
    )
    .unwrap();
    drop(keys);
    let (s, mut admin) = Supervisor::start(&w).await;
    s.call(&w.viewer, VIEWER, None, 404).await;
    s.call(&w.stranger, VIEWER, None, 404).await;
    let line = format!("{}{}", bind("editor", "nx-104"), " ".repeat(4096));
    writeln!(admin.0.get_mut(), "{line}").unwrap();
    assert_eq!(admin.0.read_line(&mut String::new()).unwrap(), 0);
    s.call(&w.editor, VIEWER, None, 404).await;
    s.post(&w.editor, fixture(), 404).await;
}

#[tokio::test]
async fn operator_attests_distinct_active_accounts_and_cannot_reassign_bindings() {
    let w = Workspace::new(REPO);
    let mut keys = CredentialStore::open(w.dir.join("auth")).unwrap();
    keys.disable_account("alpha", "stranger").unwrap();
    let importer = mint(
        &mut keys,
        "alpha",
        "editor",
        CreateKeyMeta {
            scopes: vec!["iotadb:review:import".into()],
            ..Default::default()
        },
    );
    let repo = format!("repo:{REPO}");
    for (object, relation) in [
        ("workspace:w", "read"),
        ("oxynote:w:p", "read"),
        (&repo, "read"),
        (&repo, "record"),
    ] {
        keys.rel_write(
            "alpha",
            object,
            relation,
            &format!("importer:{}", importer.id),
        )
        .unwrap();
    }
    keys.add_member("alpha", "team", "editor").unwrap();
    keys.rel_write("alpha", "oxynote:w:p", "read", "group:team#member")
        .unwrap();
    drop(keys);

    let (s, mut admin) = Supervisor::start(&w).await;
    s.call(&w.editor, VIEWER, None, 404).await;
    s.post(&w.editor, fixture(), 404).await;
    admin.expect(read("grant_page_read"), Some("unbound"));
    for account in ["missing", "stranger", "editor#other"] {
        admin.expect(bind(account, "nx-104"), Some("invalid"));
    }
    let mut wrong = bind("editor", "nx-104");
    wrong["tenant"] = json!("beta");
    admin.expect(wrong, Some("invalid"));
    admin.expect(bind("editor", "editor@example.invalid"), Some("invalid"));
    admin.expect(bind("editor", "nx-104"), None);
    admin.expect(bind("editor", "nx-104"), None);
    admin.expect(bind("editor", "nx-205"), Some("conflict"));
    admin.expect(bind("viewer", "nx-104"), Some("conflict"));
    admin.expect(bind("viewer", "nx-205"), None);
    for key in [&w.preexisting_machine, &importer.key] {
        s.call(key, VIEWER, None, 404).await;
    }
    s.post(&importer.key, fixture(), 200).await;
    s.post(
        &importer.key,
        request(json!({"op":"recall","repo":REPO})),
        404,
    )
    .await;
    s.call(&w.other, VIEWER, None, 401).await;
    s.call(&w.stranger, VIEWER, None, 401).await;
    assert_eq!(
        s.call(&w.viewer, VIEWER, None, 200).await,
        json!({"tenant":"alpha","nexus_user_id":"nx-205","actor":"user:viewer"})
    );
    for (field, value) in [
        ("repo", "github.com/Example/App"),
        ("tenant", "beta"),
        ("relation", "edit"),
        ("account", "editor#member"),
    ] {
        let mut bad = read("revoke_repo_read");
        bad[field] = json!(value);
        admin.expect(bad, Some("invalid"));
    }
    // Removing a direct read cannot cancel an inherited one.
    admin.expect(read("revoke_page_read"), Some("still_granted"));
    s.post(&w.editor, fixture(), 200).await;
}

async fn views(s: &Server, key: &str, expected: u16) {
    s.preview(key, LIVE, expected).await;
    s.call(key, LIVE, None, expected).await;
    s.post(
        key,
        request(json!({"op":"resolve","block":"live"})),
        expected,
    )
    .await;
    for (op, field) in [("recall", "records"), ("expertise", "experts")] {
        let result = s
            .post(key, request(json!({"op":op,"repo":REPO})), expected)
            .await;
        if expected == 200 {
            assert_eq!(result[field].as_array().unwrap().len(), 1);
        } else {
            assert_eq!(result, json!({"error":"unavailable"}));
        }
    }
}

async fn denied(s: &Server, w: &Workspace, retry: &Value) {
    views(s, &w.editor, 404).await;
    s.post(&w.editor, retry.clone(), 404).await;
    s.post(&w.editor, status(), 404).await;
    s.post(&w.editor, fixture(), 404).await;
    views(s, &w.viewer, 200).await;
}

#[tokio::test]
async fn external_revocation_is_immediate_and_survives_crash_and_disconnect() {
    let w = Workspace::new(REPO);
    // Give both active readers the same permissions before starting the sole
    // writer. Only the viewer gets a Nexus binding on the first boot.
    {
        let mut keys = CredentialStore::open(w.dir.join("auth")).unwrap();
        let repo = format!("repo:{REPO}");
        keys.rel_write("alpha", &repo, "read", "user:stranger")
            .unwrap();
        for subject in ["user:viewer", "user:stranger"] {
            for object in ["workspace:w", "oxynote:w:p", &repo] {
                assert!(keys.rel_check("alpha", object, "read", subject));
            }
        }
    }
    let (s, mut admin) = Supervisor::start(&w).await;
    admin.expect(bind("editor", "nx-104"), None);
    admin.expect(bind("viewer", "nx-205"), None);
    let identity = json!({"tenant":"alpha","nexus_user_id":"nx-104","actor":"user:editor"});
    assert_eq!(s.call(&w.editor, VIEWER, None, 200).await, identity);
    let id = &s.post(&w.editor, fixture(), 200).await["id"];
    s.post(
        &w.editor,
        request(json!({"op":"link","block":"b","id":id})),
        200,
    )
    .await;
    let retry = retract(id, 1);
    let receipt = s.post(&w.editor, retry.clone(), 200).await;
    assert_eq!(receipt["actor"], identity["actor"]);
    let mut other = fixture();
    other["action"]["review"]["comment"] = json!(456);
    other["action"]["review"]["source_url"] =
        json!(format!("https://{REPO}/pull/5#discussion_r456"));
    let live = &s.post(&w.editor, other, 200).await["id"];
    for page in ["p", "q"] {
        let mut link = request(json!({"op":"link","block":"live","id":live}));
        link["page"] = json!(page);
        s.post(&w.editor, link, 200).await;
    }
    views(&s, &w.editor, 200).await;
    views(&s, &w.viewer, 200).await;
    admin.expect(read("revoke_repo_read"), None);
    denied(&s, &w, &retry).await;
    s.preview(&w.editor, "/oxynote/v1/w/q/live", 404).await;
    drop(s);
    drop(admin);

    let (s, mut admin) = Supervisor::start(&w).await;
    assert_eq!(s.call(&w.editor, VIEWER, None, 200).await, identity);
    denied(&s, &w, &retry).await;
    admin.expect(read("grant_repo_read"), None);
    views(&s, &w.editor, 200).await;
    assert_eq!(s.post(&w.editor, retry.clone(), 200).await, receipt);
    admin.expect(read("revoke_page_read"), None);
    denied(&s, &w, &retry).await;
    s.preview(&w.editor, "/oxynote/v1/w/q/live", 200).await;
    drop(admin);
    denied(&s, &w, &retry).await;
    drop(s);

    // No supervisor on this boot. The tenant still requires a binding.
    let s = w.start(true).await;
    assert_eq!(s.call(&w.editor, VIEWER, None, 200).await, identity);
    denied(&s, &w, &retry).await;
    s.preview(&w.editor, "/oxynote/v1/w/q/live", 200).await;
    let resolve = request(json!({"op":"resolve","block":"live"}));
    assert_eq!(s.post(&w.viewer, resolve.clone(), 200).await["id"], *live);
    s.call(&w.stranger, VIEWER, None, 404).await;
    s.call(&w.stranger, LIVE, None, 404).await;
    s.post(&w.stranger, resolve.clone(), 404).await;
    drop(s);
    let (s, mut admin) = Supervisor::start(&w).await;
    // Binding alone now lets that same account resolve the same evidence.
    admin.expect(bind("stranger", "nx-306"), None);
    assert_eq!(s.post(&w.stranger, resolve, 200).await["id"], *live);
    admin.expect(read("grant_page_read"), None);
    drop(s);
    let s = w.start(true).await;
    views(&s, &w.editor, 200).await;
    assert_eq!(s.post(&w.editor, status(), 200).await, receipt);
}

//! Review memory over real HTTP, with disposable identities and a SIGKILL control.
mod common;
#[cfg(target_os = "linux")]
#[path = "review_memory/supervised.rs"]
mod supervised;

use iotadb::http_stack::{header_value, Client};
use kleis::{CreateKeyMeta, CredentialStore, NewKey};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Workspace {
    dir: PathBuf,
    ports: [u16; 3],
    preexisting_machine: String,
    editor: String,
    viewer: String,
    stranger: String,
    other: String,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Server(Child, String);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn mint(keys: &mut CredentialStore, tenant: &str, owner: &str, mut meta: CreateKeyMeta) -> NewKey {
    meta.scopes.push("iotadb:access".into());
    keys.create_with_meta(tenant, owner, "fixture", None, 1, meta)
        .unwrap()
}

impl Workspace {
    fn new(repo: &str) -> Self {
        let ports = std::array::from_fn(|_| common::free_port());
        let dir = std::env::temp_dir().join(format!("review-{}-{}", std::process::id(), ports[0]));
        std::fs::create_dir(&dir).unwrap();
        let mut keys = CredentialStore::open(dir.join("auth")).unwrap();
        // The unbound key predates the account. Kleis defaults its subject to the owner.
        let preexisting_machine = mint(&mut keys, "alpha", "editor", Default::default()).key;
        let mut human = |tenant: &str, user: &str| {
            let email = format!("{user}@example.invalid");
            assert!(keys
                .create_account(tenant, user, "fixture", &email, user)
                .unwrap());
            let signed_in = keys.authenticate(tenant, user, "fixture").unwrap();
            let meta = CreateKeyMeta {
                owner_sub: signed_in.username,
                account_bound: true,
                ..Default::default()
            };
            mint(&mut keys, tenant, "session", meta).key
        };
        let editor = human("alpha", "editor");
        let viewer = human("alpha", "viewer");
        let stranger = human("alpha", "stranger");
        let other = human("beta", "viewer");
        let object = format!("repo:{repo}");
        for subject in ["user:editor", "user:viewer", "user:stranger"] {
            for resource in ["workspace:w", "oxynote:w:p", "oxynote:w:q", &object] {
                if subject != "user:stranger" || resource != object {
                    keys.rel_write("alpha", resource, "read", subject).unwrap();
                }
            }
        }
        for page in ["oxynote:w:p", "oxynote:w:q"] {
            keys.rel_write("alpha", page, "edit", "user:editor")
                .unwrap();
        }
        for permission in ["record", "link", "retract"] {
            keys.rel_write("alpha", &object, permission, "user:editor")
                .unwrap();
        }
        Self {
            dir,
            ports,
            preexisting_machine,
            editor,
            viewer,
            stranger,
            other,
        }
    }

    fn command(&self, durable: bool) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.env_clear()
            .args(self.ports.map(|p| p.to_string()))
            .env("IOTADB_KLEIS_DIR", self.dir.join("auth"))
            .env("IOTADB_AUTH_TENANT", "alpha")
            .stdout(Stdio::null());
        if durable {
            cmd.env("IOTADB_DATA_DIR", self.dir.join("data"));
        } else {
            cmd.env("IOTADB_EPHEMERAL", "1");
        }
        cmd
    }

    async fn start(&self, durable: bool) -> Server {
        self.launch(self.command(durable)).await
    }

    async fn launch(&self, mut cmd: Command) -> Server {
        let mut server = Server(
            cmd.spawn().unwrap(),
            format!("http://127.0.0.1:{}", self.ports[0]),
        );
        for _ in 0..400 {
            assert!(server.0.try_wait().unwrap().is_none());
            if std::net::TcpStream::connect(("127.0.0.1", self.ports[0])).is_ok() {
                return server;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("review server did not start");
    }
}

fn request(action: Value) -> Value {
    json!({"workspace":"w","page":"p","action":action})
}

impl Server {
    async fn preview(&self, key: &str, href: &str, status: u16) -> String {
        let response = Client::new()
            .get(format!("{}{href}", self.1))
            .header("authorization", header_value(format!("Bearer {key}")))
            .header("accept", header_value("text/html,application/xhtml+xml"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .unwrap()
                .to_str()
                .unwrap(),
            "private, no-store"
        );
        String::from_utf8(response.bytes().await.to_vec()).unwrap()
    }

    async fn call(&self, key: &str, path: &str, body: Option<Value>, expected: u16) -> Value {
        let client = Client::new();
        let url = format!("{}{path}", self.1);
        let req = match body {
            Some(value) => client.post(url).body(value.to_string()),
            None => client.get(url),
        };
        let response = req
            .header("authorization", header_value(format!("Bearer {key}")))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), expected);
        if expected == 401 || path.starts_with("/__iotadb") {
            return Value::Null;
        }
        assert_eq!(
            response
                .headers()
                .get("cache-control")
                .unwrap()
                .to_str()
                .unwrap(),
            "private, no-store"
        );
        serde_json::from_slice(&response.bytes().await).unwrap()
    }

    async fn post(&self, key: &str, body: Value, expected: u16) -> Value {
        self.call(key, "/review/v1", Some(body), expected).await
    }
}

fn fixture() -> Value {
    request(json!({"op":"record","review":{
        "repo":"github.com/example/app","pr":5,"file":"src/lib.rs","reviewer":"sam",
        "date":"2026-01-02T01:02:03Z","revision":"ab".repeat(20),"comment":123,
        "source_url":"https://github.com/example/app/pull/5#discussion_r123"
    }}))
}

fn retract(id: &Value, generation: u64) -> Value {
    request(
        json!({"op":"retract","block":"b","id":id,"generation":generation,
        "operation_id":"op-123","reason":"incorrect"}),
    )
}

fn status() -> Value {
    request(json!({"op":"retract_status","operation_id":"op-123"}))
}

fn unlink(id: &Value, generation: u64) -> Value {
    request(json!({"op":"unlink","block":"b","id":id,"generation":generation}))
}

#[tokio::test]
async fn unlink_is_scoped_and_stale_mutations_cannot_follow_a_relink() {
    let repo = "github.com/example/app";
    let w = Workspace::new(repo);
    let s = w.start(true).await;
    let id = &s.post(&w.editor, fixture(), 200).await["id"];
    let link = request(json!({"op":"link","block":"b","id":id}));
    let resolve = request(json!({"op":"resolve","block":"b"}));
    for page in ["p", "q"] {
        let mut command = link.clone();
        command["page"] = json!(page);
        let first = s.post(&w.editor, command.clone(), 200).await;
        assert_eq!(first["generation"], 1);
        assert_eq!(s.post(&w.editor, command, 200).await, first);
    }
    let mut duplicate = link.clone();
    duplicate["action"]["block"] = json!("second");
    s.post(&w.editor, duplicate, 200).await;
    s.post(&w.viewer, unlink(id, 1), 404).await;
    s.post(&w.other, unlink(id, 1), 401).await;
    let ack = s.post(&w.editor, unlink(id, 1), 200).await;
    assert_eq!(ack, json!({"unlinked":true,"generation":1}));
    s.preview(&w.viewer, "/oxynote/v1/w/p/b", 404).await;
    s.post(&w.viewer, resolve.clone(), 404).await;
    s.preview(&w.viewer, "/oxynote/v1/w/p/second", 200).await;
    for (op, field) in [("recall", "records"), ("expertise", "experts")] {
        let result = s
            .post(&w.viewer, request(json!({"op":op,"repo":repo})), 200)
            .await;
        assert_eq!(result[field].as_array().unwrap().len(), 1);
    }
    let mut second = unlink(id, 1);
    second["action"]["block"] = json!("second");
    s.post(&w.editor, second, 200).await;
    drop(s);
    let s = w.start(true).await;
    assert_eq!(s.post(&w.editor, unlink(id, 1), 200).await, ack);
    for (op, field) in [("recall", "records"), ("expertise", "experts")] {
        let mut query = request(json!({"op":op,"repo":repo}));
        assert_eq!(
            s.post(&w.viewer, query.clone(), 200).await[field],
            json!([])
        );
        query["page"] = json!("q");
        assert_eq!(
            s.post(&w.viewer, query, 200).await[field]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    s.preview(&w.viewer, "/oxynote/v1/w/q/b", 200).await;
    assert_eq!(s.post(&w.editor, link, 200).await["generation"], 2);
    s.post(&w.editor, unlink(id, 1), 404).await;
    s.post(&w.editor, retract(id, 1), 404).await;
    s.post(&w.editor, status(), 404).await;
    assert_eq!(s.post(&w.viewer, resolve, 200).await["generation"], 2);
    s.post(&w.editor, retract(id, 2), 200).await;
    s.preview(&w.viewer, "/oxynote/v1/w/q/b", 404).await;
}

#[tokio::test]
async fn a_lost_reply_can_be_recovered_after_restart_and_block_reuse() {
    let repo = "github.com/example/app";
    let w = Workspace::new(repo);
    // A second account with the same rights must not receive the actor's receipt.
    let mut keys = CredentialStore::open(w.dir.join("auth")).unwrap();
    keys.rel_write("alpha", "oxynote:w:p", "edit", "user:viewer")
        .unwrap();
    keys.rel_write("alpha", &format!("repo:{repo}"), "retract", "user:viewer")
        .unwrap();
    drop(keys);
    let s = w.start(true).await;
    let id = &s.post(&w.editor, fixture(), 200).await["id"];
    let link = |id: &Value| request(json!({"op":"link","block":"b","id":id}));
    s.post(&w.editor, link(id), 200).await;
    let command = retract(id, 1);
    for field in ["operation_id", "reason", "generation"] {
        let mut malformed = command.clone();
        malformed["action"].as_object_mut().unwrap().remove(field);
        s.post(&w.editor, malformed, 400).await;
    }
    for (field, value) in [
        ("reason", json!("free text")),
        ("operation_id", json!("")),
        ("operation_id", json!("a".repeat(129))),
        ("operation_id", json!("a/b")),
        ("generation", json!(0)),
        ("actor", json!("user:viewer")),
        ("scope", json!("page")),
    ] {
        let mut malformed = command.clone();
        malformed["action"][field] = value;
        s.post(&w.editor, malformed, 400).await;
    }
    s.post(&w.editor, status(), 404).await;
    // Discard the first response before parsing it. SIGKILL the server and recover
    // only from the operation ID, without resolving the now unavailable evidence.
    let response = Client::new()
        .post(format!("{}/review/v1", s.1))
        .header(
            "authorization",
            header_value(format!("Bearer {}", w.editor)),
        )
        .body(command.to_string())
        .send()
        .await
        .unwrap();
    drop(response);
    drop(s);
    let s = w.start(true).await;
    s.preview(&w.editor, "/oxynote/v1/w/p/b", 404).await;
    let receipt = s.post(&w.editor, status(), 200).await;
    let at = receipt["at"].as_str().unwrap();
    assert!(at.ends_with('Z') && at.len() == 20);
    assert_eq!(
        receipt,
        json!({"retracted":true,"operation_id":"op-123","actor":"user:editor",
        "tenant":"alpha","workspace":"w","page":"p","block":"b","generation":1,"id":id,
        "repo":repo,"reason":"incorrect","scope":"tenant","at":at})
    );
    for request in [command.clone(), status()] {
        s.post(&w.viewer, request.clone(), 404).await;
        s.post(&w.other, request.clone(), 401).await;
        let mut elsewhere = request;
        elsewhere["page"] = json!("q");
        s.post(&w.editor, elsewhere, 404).await;
    }
    let mut different = command.clone();
    different["action"]["operation_id"] = json!("op-456");
    s.post(&w.editor, different, 404).await;
    s.post(
        &w.editor,
        request(json!({"op":"retract_status","operation_id":"op-456"})),
        404,
    )
    .await;
    s.post(&w.editor, unlink(id, 1), 200).await;
    let mut other = fixture();
    other["action"]["review"]["comment"] = json!(456);
    other["action"]["review"]["source_url"] =
        json!(format!("https://{repo}/pull/5#discussion_r456"));
    let new_id = &s.post(&w.editor, other, 200).await["id"];
    assert_eq!(s.post(&w.editor, link(new_id), 200).await["generation"], 2);
    drop(s);
    let s = w.start(true).await;
    let journal_len = || {
        std::fs::metadata(w.dir.join("data/posting.log"))
            .unwrap()
            .len()
    };
    let before = journal_len();
    assert_eq!(s.post(&w.editor, status(), 200).await, receipt);
    assert_eq!(s.post(&w.editor, command.clone(), 200).await, receipt);
    for (field, value) in [
        ("id", new_id.clone()),
        ("block", json!("other")),
        ("generation", json!(2)),
        ("reason", json!("sensitive")),
    ] {
        let mut changed = command.clone();
        changed["action"][field] = value;
        s.post(&w.editor, changed, 409).await;
    }
    s.post(&w.editor, retract(new_id, 2), 409).await;
    assert_eq!(journal_len(), before);
    assert_eq!(
        s.call(&w.viewer, "/oxynote/v1/w/p/b", None, 200).await["id"],
        *new_id
    );
}

#[tokio::test]
async fn an_incomplete_final_record_publishes_neither_tombstone_nor_receipt() {
    let w = Workspace::new("github.com/example/app");
    let s = w.start(true).await;
    let id = &s.post(&w.editor, fixture(), 200).await["id"];
    s.post(
        &w.editor,
        request(json!({"op":"link","block":"b","id":id})),
        200,
    )
    .await;
    s.post(&w.editor, retract(id, 1), 200).await;
    drop(s);
    // Model a torn append in this stopped fixture. If the two changes were
    // separate journal entries, one of them would survive the missing byte.
    let log = std::fs::OpenOptions::new()
        .write(true)
        .open(w.dir.join("data/posting.log"))
        .unwrap();
    log.set_len(log.metadata().unwrap().len() - 1).unwrap();
    drop(log);
    let s = w.start(true).await;
    s.post(&w.editor, status(), 404).await;
    s.preview(&w.viewer, "/oxynote/v1/w/p/b", 200).await;
    let receipt = s.post(&w.editor, retract(id, 1), 200).await;
    assert_eq!(s.post(&w.editor, status(), 200).await, receipt);
    s.preview(&w.viewer, "/oxynote/v1/w/p/b", 404).await;
}

#[tokio::test]
async fn only_bound_accounts_can_use_viewer_and_editor_grants() {
    let repo = "github.com/example/app";
    let w = Workspace::new(repo);
    let mut keys = CredentialStore::open(w.dir.join("auth")).unwrap();
    let same_subject = mint(
        &mut keys,
        "alpha",
        "machine",
        CreateKeyMeta {
            owner_sub: "editor".into(),
            ..Default::default()
        },
    );
    let importer_meta = CreateKeyMeta {
        scopes: vec!["iotadb:review:import".into()],
        ..Default::default()
    };
    let importer = mint(&mut keys, "alpha", "editor", importer_meta.clone());
    let replacement = mint(&mut keys, "alpha", "editor", importer_meta.clone());
    let mixed = mint(
        &mut keys,
        "alpha",
        "editor",
        CreateKeyMeta {
            account_bound: true,
            ..importer_meta
        },
    );
    // Even excessive service grants cannot turn an importer into a viewer or
    // editor. The same tuples on an ordinary machine key do not enable import.
    let source = format!("repo:{repo}");
    for service in [&importer, &same_subject] {
        let subject = format!("importer:{}", service.id);
        for (object, relation) in [
            ("workspace:w", "read"),
            ("oxynote:w:p", "read"),
            ("oxynote:w:p", "edit"),
            (&source, "read"),
            (&source, "record"),
            (&source, "link"),
            (&source, "retract"),
        ] {
            keys.rel_write("alpha", object, relation, &subject).unwrap();
        }
    }
    drop(keys);
    let s = w.start(true).await;
    for key in [&w.editor, &w.preexisting_machine, &mixed.key, &importer.key] {
        s.call(key, "/review/v1/viewer", None, 404).await;
    }
    let id = &s.post(&importer.key, fixture(), 200).await["id"];
    let mut other = fixture();
    other["action"]["review"]["repo"] = json!("github.com/example/other");
    other["action"]["review"]["source_url"] =
        json!("https://github.com/example/other/pull/5#discussion_r123");
    s.post(&importer.key, other, 404).await;
    let link = request(json!({"op":"link","block":"b","id":id}));
    let retract = retract(id, 1);
    let resolve = request(json!({"op":"resolve","block":"b"}));
    let href = "/oxynote/v1/w/p/b";
    s.post(&w.editor, link.clone(), 200).await;
    for (key, record_status) in [
        (&w.preexisting_machine, 404),
        (&same_subject.key, 404),
        (&replacement.key, 404),
        (&mixed.key, 404),
        (&importer.key, 200),
    ] {
        s.post(key, fixture(), record_status).await;
        s.preview(key, href, 404).await;
        s.call(key, href, None, 404).await;
        s.post(key, resolve.clone(), 404).await;
        for op in ["recall", "expertise"] {
            s.post(key, request(json!({"op":op,"repo":repo})), 404)
                .await;
        }
        s.post(key, link.clone(), 404).await;
        s.post(key, unlink(id, 1), 404).await;
        s.post(key, retract.clone(), 404).await;
    }
    assert_eq!(s.post(&w.viewer, resolve.clone(), 200).await["id"], *id);
    drop(s);

    // The account and service tuples are still present after revocation.
    let mut keys = CredentialStore::open(w.dir.join("auth")).unwrap();
    assert!(keys.revoke("alpha", &importer.id).unwrap());
    assert!(keys.disable_account("alpha", "viewer").unwrap());
    assert!(keys.rel_check("alpha", &source, "read", "user:viewer"));
    let service = format!("importer:{}", importer.id);
    assert!(keys.rel_check("alpha", &source, "record", &service));
    drop(keys);
    let s = w.start(true).await;
    s.post(&importer.key, fixture(), 401).await;
    s.post(&replacement.key, fixture(), 404).await;
    s.post(&w.viewer, resolve.clone(), 401).await;
    assert_eq!(s.post(&w.editor, resolve, 200).await["id"], *id);
    s.post(&w.editor, retract, 200).await;
    s.post(&w.preexisting_machine, status(), 404).await;
    s.post(&replacement.key, status(), 404).await;
    s.preview(&w.editor, href, 404).await;
}

#[tokio::test]
async fn a_revoked_grant_stops_a_live_viewer_on_the_next_lookup() {
    use iotadb::http_stack::{Method, Request};
    use iotadb::posting_durable::PostingStore;
    use iotadb_server::{face_auth, review_api};
    use std::sync::{Arc, Mutex};

    let w = Workspace::new("github.com/example/app");
    let keys = Arc::new(Mutex::new(
        CredentialStore::open(w.dir.join("auth")).unwrap(),
    ));
    let guard = Arc::new(face_auth::FaceAuth::new(keys.clone(), "alpha"));
    let posting = Arc::new(Mutex::new(PostingStore::open(&w.dir.join("data")).unwrap()));
    let router = review_api::router(posting, guard.clone()).layer(face_auth::http_gate(guard));
    let edit = |body: Value| {
        Request::new(Method::POST, "/review/v1".parse().unwrap())
            .with_header(
                "authorization",
                header_value(format!("Bearer {}", w.editor)),
            )
            .with_body(body.to_string())
    };
    let reply = router.handle(edit(fixture())).await;
    let saved: Value = serde_json::from_slice(&reply.bytes().await).unwrap();
    let link = request(json!({"op":"link","block":"b","id":saved["id"]}));
    assert_eq!(router.handle(edit(link)).await.status().as_u16(), 200);
    let view = || {
        Request::new(Method::GET, "/oxynote/v1/w/p/b".parse().unwrap()).with_header(
            "authorization",
            header_value(format!("Bearer {}", w.viewer)),
        )
    };
    for resource in ["workspace:w", "oxynote:w:p", "repo:github.com/example/app"] {
        assert_eq!(router.handle(view()).await.status().as_u16(), 200);
        keys.lock()
            .unwrap()
            .rel_delete("alpha", resource, "read", "user:viewer")
            .unwrap();
        assert_eq!(router.handle(view()).await.status().as_u16(), 404);
        keys.lock()
            .unwrap()
            .rel_write("alpha", resource, "read", "user:viewer")
            .unwrap();
    }
    let repo = "repo:github.com/example/app";
    let remove = unlink(&saved["id"], 1);
    let retract = retract(&saved["id"], 1);
    let grants = [
        ("workspace:w", "read"),
        ("oxynote:w:p", "read"),
        ("oxynote:w:p", "edit"),
        (repo, "read"),
        (repo, "link"),
        (repo, "retract"),
    ];
    for (object, relation) in grants {
        keys.lock()
            .unwrap()
            .rel_delete("alpha", object, relation, "user:editor")
            .unwrap();
        if relation != "retract" {
            assert_eq!(
                router.handle(edit(remove.clone())).await.status().as_u16(),
                404
            );
        }
        if relation != "link" {
            assert_eq!(
                router.handle(edit(retract.clone())).await.status().as_u16(),
                404
            );
        }
        keys.lock()
            .unwrap()
            .rel_write("alpha", object, relation, "user:editor")
            .unwrap();
    }
    assert_eq!(
        router.handle(edit(retract.clone())).await.status().as_u16(),
        200
    );
    for (object, relation) in grants {
        keys.lock()
            .unwrap()
            .rel_delete("alpha", object, relation, "user:editor")
            .unwrap();
        let expected = if relation == "link" { 200 } else { 404 };
        for command in [status(), retract.clone()] {
            assert_eq!(
                router.handle(edit(command)).await.status().as_u16(),
                expected
            );
        }
        keys.lock()
            .unwrap()
            .rel_write("alpha", object, relation, "user:editor")
            .unwrap();
        assert_eq!(router.handle(edit(status())).await.status().as_u16(), 200);
    }
}

#[tokio::test]
async fn missing_or_malformed_provenance_is_refused() {
    let w = Workspace::new("github.com/example/app");
    let s = w.start(true).await;
    for field in [
        "repo",
        "pr",
        "file",
        "reviewer",
        "date",
        "revision",
        "comment",
        "source_url",
    ] {
        let mut r = fixture();
        r["action"]["review"].as_object_mut().unwrap().remove(field);
        assert_eq!(s.post(&w.editor, r, 400).await["field"], field);
    }
    for (field, bad) in [
        ("file", "../src"),
        ("file", "/abs"),
        ("date", "2026-02-30T01:02:03Z"),
        ("reviewer", ""),
        ("source_url", "https://example.com/"),
        ("repo", "github.com/A/b"),
    ] {
        let mut r = fixture();
        r["action"]["review"][field] = json!(bad);
        assert_eq!(s.post(&w.editor, r, 400).await["field"], field);
    }
    let mut spoof = fixture();
    spoof["tenant"] = json!("alpha");
    s.post(&w.viewer, spoof, 400).await;
    s.post(&w.viewer, fixture(), 404).await;
    let private = format!(
        "/__iotadb_review_v1_{}",
        kleis::sha256::sha256_hex(b"alpha")
    );
    s.call(
        &w.editor,
        &format!("{private}/posting/ingest"),
        Some(json!({"id":1,"text":"overwrite"})),
        400,
    )
    .await;
    s.call(&w.editor, &format!("{private}/bm25?q=overwrite"), None, 400)
        .await;
}

#[tokio::test]
async fn expertise_counts_distinct_reviews_and_filters_files() {
    let repo = "github.com/example/app";
    let w = Workspace::new(repo);
    let s = w.start(true).await;
    for (comment, pr, file, author) in [
        (1, 1, "a", "lee"),
        (2, 2, "a", "lee"),
        (3, 1, "a", "sam"),
        (4, 1, "<script>", "sam"),
        (5, 1, "a", "ada"),
    ] {
        let mut r = fixture();
        let review = &mut r["action"]["review"];
        review["reviewer"] = json!(author);
        review["comment"] = json!(comment);
        review["pr"] = json!(pr);
        review["file"] = json!(file);
        review["source_url"] = json!(format!("https://{repo}/pull/{pr}#discussion_r{comment}"));
        let id = s.post(&w.editor, r, 200).await["id"].clone();
        let link = |block: String| request(json!({"op":"link","block":block,"id":id}));
        s.post(&w.editor, link(comment.to_string()), 200).await;
        if comment == 1 {
            s.post(&w.editor, link("duplicate".into()), 200).await;
        }
    }
    let html = s.preview(&w.viewer, "/oxynote/v1/w/p/4", 200).await;
    assert!(html.contains("&lt;script&gt;") && !html.contains("<script>"));
    let ranks = s
        .post(
            &w.viewer,
            request(json!({"op":"expertise","repo":repo})),
            200,
        )
        .await;
    let experts = ranks["experts"].as_array().unwrap();
    assert_eq!(
        experts
            .iter()
            .map(|e| e["reviewer"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["lee", "sam", "ada"]
    );
    assert_eq!(experts[0]["prs"], 2);
    assert_eq!(experts[0]["records"].as_array().unwrap().len(), 2);
    assert_eq!(experts[1]["files"], 2);
    let filtered = s
        .post(
            &w.viewer,
            request(json!({"op":"recall","repo":repo,"file":"a","pr":2})),
            200,
        )
        .await;
    assert_eq!(filtered["records"].as_array().unwrap().len(), 1);
    assert_eq!(filtered["records"][0]["review"]["reviewer"], "lee");
}

async fn exercise(record: Value, recall: Value, expertise: Value, durable: bool) {
    let review = &record["action"]["review"];
    let repo = review["repo"].as_str().unwrap();
    let w = Workspace::new(repo);
    let s = w.start(durable).await;
    let saved = s.post(&w.editor, record.clone(), 200).await;
    assert_eq!(saved["durable"], durable);
    let id = &saved["id"];
    assert_eq!(s.post(&w.editor, record.clone(), 200).await["id"], *id);
    let link = request(json!({"op":"link","block":"b","id":id}));
    s.post(&w.viewer, link.clone(), 404).await;
    let href = s.post(&w.editor, link.clone(), 200).await["href"]
        .as_str()
        .unwrap()
        .to_owned();
    let mut another = link.clone();
    another["page"] = json!("q");
    s.post(&w.editor, another, 200).await;
    let html = s.preview(&w.viewer, &href, 200).await;
    assert!(html.contains(&format!(
        "href=\"{}\"",
        review["source_url"].as_str().unwrap()
    )));
    let denied = s.preview(&w.stranger, &href, 404).await;
    let missing = s.call(&w.viewer, "/oxynote/v1/w/p/absent", None, 404).await;
    assert_eq!(denied, missing.to_string());
    assert_eq!(s.call(&w.stranger, &href, None, 404).await, missing);
    s.call(&w.other, &href, None, 401).await;
    s.call(&w.viewer, "/oxynote/v1/w/unknown/b", None, 404)
        .await;
    s.call(&w.viewer, "/oxynote/v1/other/p/b", None, 404).await;
    s.post(&w.stranger, recall.clone(), 404).await;
    s.post(&w.stranger, expertise.clone(), 404).await;
    assert_eq!(s.call(&w.viewer, &href, None, 200).await["review"], *review);
    assert_eq!(
        s.post(&w.viewer, recall.clone(), 200).await["records"][0]["id"],
        *id
    );
    let retract = retract(id, 1);
    s.post(&w.viewer, retract.clone(), 404).await;
    if !durable {
        s.post(&w.editor, retract.clone(), 500).await;
        s.post(&w.editor, status(), 404).await;
        s.preview(&w.viewer, &href, 200).await;
    }
    drop(s);
    // Remove only the viewer's page grant. The same principal can still read q.
    CredentialStore::open(w.dir.join("auth"))
        .unwrap()
        .rel_delete("alpha", "oxynote:w:p", "read", "user:viewer")
        .unwrap();
    let s = w.start(durable).await;
    assert_eq!(s.call(&w.viewer, &href, None, 404).await, missing);
    s.post(&w.viewer, recall.clone(), 404).await;
    s.post(&w.viewer, expertise.clone(), 404).await;
    let recalled = s.post(&w.editor, recall.clone(), 200).await;
    if !durable {
        assert_eq!(recalled["records"], json!([]));
        s.call(&w.editor, &href, None, 404).await;
        return;
    }
    assert_eq!(recalled["records"][0]["review"], *review);
    assert_eq!(
        s.call(&w.viewer, "/oxynote/v1/w/q/b", None, 200).await["id"],
        *id
    );
    let ranked = s.post(&w.editor, expertise.clone(), 200).await;
    assert_eq!(ranked["experts"][0]["reviewer"], review["reviewer"]);
    assert_eq!(ranked["experts"][0]["records"][0]["id"], *id);
    assert_eq!(
        ranked["experts"][0]["records"][0]["source_url"],
        review["source_url"]
    );
    let receipt = s.post(&w.editor, retract.clone(), 200).await;
    assert_eq!(s.post(&w.editor, retract.clone(), 200).await, receipt);
    assert_eq!(s.preview(&w.editor, &href, 404).await, denied);
    assert_eq!(
        s.call(&w.viewer, "/oxynote/v1/w/q/b", None, 404).await,
        missing
    );
    assert_eq!(
        s.post(&w.editor, recall.clone(), 200).await["records"],
        json!([])
    );
    assert_eq!(
        s.post(&w.editor, expertise.clone(), 200).await["experts"],
        json!([])
    );
    drop(s);
    let s = w.start(true).await;
    assert_eq!(s.post(&w.editor, status(), 200).await, receipt);
    assert_eq!(s.post(&w.editor, retract, 200).await, receipt);
    assert_eq!(s.call(&w.editor, &href, None, 404).await, missing);
    s.post(&w.editor, record, 409).await;
    s.post(&w.editor, link, 404).await;
    assert_eq!(s.post(&w.editor, recall, 200).await["records"], json!([]));
    assert_eq!(
        s.post(&w.editor, expertise, 200).await["experts"],
        json!([])
    );
}

#[tokio::test]
async fn journal_retains_evidence_and_retraction_but_ephemeral_does_not() {
    for durable in [true, false] {
        let query = |op: &str| request(json!({"repo":"github.com/example/app","op":op}));
        exercise(fixture(), query("recall"), query("expertise"), durable).await;
    }
}

#[tokio::test]
#[ignore = "needs projected review metadata and two disposable checkouts of the reviewed repository"]
async fn real_review_from_two_checkouts() {
    let run = |dir: &str, op: &str| {
        let mut cmd = Command::new("python3");
        cmd.arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../scripts/review-memory.py"
        ))
        .args(["w", "p", op])
        .current_dir(std::env::var(dir).unwrap());
        if op == "record" {
            cmd.arg("-")
                .stdin(std::fs::File::open(std::env::var("REVIEW_METADATA").unwrap()).unwrap());
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success());
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let a = "REVIEW_CHECKOUT_A";
    let b = "REVIEW_CHECKOUT_B";
    let path = |d: &str| std::fs::canonicalize(std::env::var(d).unwrap()).unwrap();
    assert_ne!(path(a), path(b));
    exercise(
        run(a, "record"),
        run(b, "recall"),
        run(b, "expertise"),
        true,
    )
    .await;
}

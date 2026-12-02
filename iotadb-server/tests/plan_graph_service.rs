//! Exercise Kleis, Servelet and the native Telos log through two real client connections.
use kleis::{CreateKeyMeta, CredentialStore};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Barrier;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TENANT: &str = "acme";

struct Fixture(PathBuf);
impl Fixture {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("plan-service-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("executors.json"), "{}").unwrap();
        Self(dir)
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn credential(store: &mut CredentialStore, tenant: &str, who: &str, write: bool) -> String {
    let mut scopes = vec!["iotadb:access".into(), "plan:read".into()];
    if write {
        scopes.push("plan:write".into());
    }
    store
        .create_with_meta(
            tenant,
            who,
            "plan-service-test",
            None,
            1,
            CreateKeyMeta {
                owner_sub: who.into(),
                scopes,
                ..Default::default()
            },
        )
        .unwrap()
        .key
}

struct Server {
    child: Child,
    port: u16,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(f: &Fixture, dataset: &str) -> Self {
        let reserve = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = reserve.local_addr().unwrap().port();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_iotadb-server"));
        cmd.args([&port.to_string(), "0", "0"])
            .env_clear()
            .env("IOTADB_DATA_DIR", f.0.join(dataset))
            .env("IOTADB_KLEIS_DIR", f.0.join("kleis"))
            .env("IOTADB_AUTH_TENANT", TENANT)
            .env("IOTADB_PLAN_TENANT", TENANT)
            .env("IOTADB_PLAN_EXECUTORS", f.0.join("executors.json"))
            .stdout(Stdio::null())
            .stderr(Stdio::inherit());
        drop(reserve);
        let mut server = Self {
            child: cmd.spawn().unwrap(),
            port,
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            assert!(
                server.child.try_wait().unwrap().is_none(),
                "service exited before listening"
            );
            assert!(
                Instant::now() < deadline,
                "timed out waiting for plan service"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        server
    }

    fn post(&self, key: &str, path: &str, body: Value) -> (u16, Value) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let auth = if key.is_empty() {
            String::new()
        } else {
            format!("Authorization: Bearer {key}\r\n")
        };
        let bytes = serde_json::to_vec(&body).unwrap();
        write!(stream, "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).unwrap();
        stream.write_all(&bytes).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let (headers, body) = response.split_once("\r\n\r\n").expect("HTTP response");
        let code = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (
            code,
            serde_json::from_str(body).unwrap_or_else(|_| Value::String(body.into())),
        )
    }

    fn http(&self, key: &str, op: &str, args: Value) -> (u16, Value) {
        self.post(key, &format!("/plan/v1/tasks/{op}"), args)
    }
    fn rpc(&self, key: &str, method: &str, params: Value) -> (u16, Value) {
        self.post(
            key,
            "/plan/v1/mcp",
            json!({"jsonrpc":"2.0","id":7,"method":method,"params":params}),
        )
    }
    fn tool(&self, key: &str, op: &str, args: Value) -> (u16, Value) {
        let (http_status, rpc) = self.rpc(
            key,
            "tools/call",
            json!({"name":format!("plan_task_{op}"),"arguments":args}),
        );
        if http_status != 200 {
            return (http_status, rpc);
        }
        assert_eq!(rpc["id"], 7, "{rpc}");
        assert!(rpc.get("error").is_none(), "{rpc}");
        let result = &rpc["result"];
        let structured = &result["structuredContent"];
        let status = if result["isError"] == true {
            structured["status"].as_u64().expect("native denial code") as u16
        } else {
            200
        };
        (status, structured.clone())
    }
}

fn ok(response: (u16, Value)) -> Value {
    assert_eq!(response.0, 200, "{}", response.1);
    response.1
}

#[test]
fn two_authenticated_interfaces_share_one_durable_claim() {
    let f = Fixture::new();
    let (alice, bob, outsider, reader) = {
        let mut store = CredentialStore::open(&f.0.join("kleis")).unwrap();
        (
            credential(&mut store, TENANT, "alice", true),
            credential(&mut store, TENANT, "bob", true),
            credential(&mut store, "other", "alice", true),
            credential(&mut store, TENANT, "reader", false),
        )
    };
    let service = Server::start(&f, "data");
    let leaf = json!({"id":"leaf"});
    assert_eq!(service.http("", "status", leaf.clone()).0, 401);
    assert_eq!(service.rpc("", "tools/list", json!({})).0, 401);
    let discovery = ok(service.rpc(&alice,"initialize",json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"plan-test","version":"1"}})));
    assert_eq!(discovery["result"]["serverInfo"]["name"], "iotadb-plan");
    let tools = ok(service.rpc(&reader, "tools/list", json!({})));
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(tools["result"]["tools"][0]["name"], "plan_task_status");
    assert_eq!(service.tool(&reader, "claim", leaf.clone()).0, 403);
    assert_eq!(
        service
            .http(&alice, "claim", json!({"id":"leaf","actor":"bob"}))
            .0,
        400
    );

    ok(service.http(
        &alice,
        "create",
        json!({"task":{"id":"gate","title":"Must finish first"}}),
    ));
    ok(service.tool(
        &bob,
        "create",
        json!({"task":{"id":"root","title":"Release","depends_on":["gate"]}}),
    ));
    ok(service.http(
        &alice,
        "decompose",
        json!({"parent":"root","children":[{"id":"middle","title":"Package"}]}),
    ));
    ok(service.tool(
        &bob,
        "decompose",
        json!({"parent":"middle","children":[{"id":"leaf","title":"Publish"}]}),
    ));
    let blocked = ok(service.tool(&reader, "status", leaf.clone()));
    assert_eq!(blocked["tasks"][0]["state"], "blocked");
    assert_eq!(blocked["tasks"][0]["blocked_by"], json!(["gate"]));
    assert_eq!(service.tool(&alice, "claim", leaf.clone()).0, 409);
    assert_eq!(service.http(&bob, "claim", leaf.clone()).0, 409);
    assert_eq!(service.http(&outsider, "status", leaf.clone()).0, 401);
    assert_eq!(service.tool(&outsider, "claim", leaf.clone()).0, 401);
    ok(service.http(&alice, "claim", json!({"id":"gate"})));
    ok(service.tool(&alice, "complete", json!({"id":"gate"})));
    assert_eq!(
        ok(service.http(&reader, "status", leaf.clone()))["tasks"][0]["state"],
        "ready"
    );

    let start = Barrier::new(2);
    let (http_result, mcp_result) = std::thread::scope(|threads| {
        let first = threads.spawn(|| {
            start.wait();
            service.http(&alice, "claim", leaf.clone())
        });
        start.wait();
        let second = service.tool(&bob, "claim", leaf.clone());
        (first.join().unwrap(), second)
    });
    let (winner, loser, name, result) = match (http_result.0, mcp_result.0) {
        (200, 409) => (&alice, &bob, "subject:alice", &http_result.1),
        (409, 200) => (&bob, &alice, "subject:bob", &mcp_result.1),
        pair => {
            panic!("expected one winner and one conflict: {pair:?}: {http_result:?} {mcp_result:?}")
        }
    };
    assert_eq!(result["tasks"][0]["task"]["owner"]["agent"], name);
    assert_eq!(service.http(loser, "complete", leaf.clone()).0, 403);
    assert_eq!(service.tool(loser, "complete", leaf.clone()).0, 403);
    assert_eq!(
        ok(service.tool(winner, "claim", leaf.clone()))["tasks"][0]["task"]["owner"]["agent"],
        name
    );
    drop(service); // SIGKILL and wait before reopening the same configured data and key directories.
    let reopened = Server::start(&f, "data");
    let current = ok(reopened.http(&reader, "status", leaf.clone()));
    assert_eq!(current["tasks"][0]["state"], "claimed");
    assert_eq!(current["tasks"][0]["task"]["owner"]["agent"], name);
    assert_eq!(reopened.http(loser, "claim", leaf.clone()).0, 409);
    assert_eq!(
        ok(reopened.http(winner, "complete", leaf.clone()))["tasks"][0]["state"],
        "completed"
    );
    assert_eq!(
        ok(reopened.tool(winner, "complete", leaf.clone()))["tasks"][0]["state"],
        "completed"
    );
    drop(reopened);
    let empty = Server::start(&f, "empty-data");
    assert_eq!(empty.tool(&reader, "status", leaf).0, 404);
    println!("blocked grandchild: HTTP/MCP 409; mixed claim: HTTP {}, MCP {}; owner after SIGKILL: {name}; wrong owner: 403; foreign tenant: 401; empty data: 404",http_result.0,mcp_result.0);
}

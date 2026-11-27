//! Generate the conformance fixtures (`tests/fixtures/*.json`) from a live catalog.
//!
//! Run on the build box, then commit the output:
//!
//! ```sh
//! cargo run -p iotadb-catalog --example dump_fixtures
//! ```
//!
//! Each file is **one route's request/response pair**: the request the scenario made, and the
//! response the server actually gave, verbatim. The scenario runs in the order written here, on a
//! catalog with a pinned clock, so every document is reproducible.
//!
//! A generated fixture is not evidence on its own — `tests/conformance.rs` proves each one is in
//! the pinned revision's shape (it re-reads every deep document through the pinned `iceberg` crate)
//! and compares it field by field against a *fresh* server. What the generator buys is that the
//! fixture is a real answer, not a hand-written guess.

use std::path::PathBuf;

use serde_json::{json, Value};
use servelet_core::Method;

#[path = "../tests/support/mod.rs"]
mod support;

use support::{grant_owner_everything, harness, Reply, OWNER, WAREHOUSE, WAREHOUSE_ROOT};

struct Case {
    /// The fixture's own id (`<route>.json`).
    id: &'static str,
    /// The contract route it exercises.
    contract: &'static str,
    method: Method,
    path: String,
    body: Option<Value>,
    headers: Vec<(String, String)>,
    subject: Option<String>,
    volatile: Vec<String>,
}

fn case(id: &'static str, contract: &'static str, method: Method, path: String) -> Case {
    Case {
        id,
        contract,
        method,
        path,
        body: None,
        headers: Vec::new(),
        subject: Some(OWNER.to_string()),
        volatile: Vec::new(),
    }
}

fn main() {
    let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    std::fs::create_dir_all(&out).expect("the fixtures directory");

    let cases = scenario();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime");

    // A fresh catalog per fixture, primed by replaying exactly the requests that precede it. Each
    // fixture therefore describes the state its own request needs, and the replay in
    // `tests/conformance.rs` — which does the same thing on one catalog — cannot disagree.
    for (index, case) in cases.iter().enumerate() {
        let reply = runtime.block_on(async {
            let h = harness();
            prime(&h, &cases[..index]).await;
            send(&h, case).await
        });
        let fixture = render(case, &reply);
        let path = out.join(format!("{}.json", case.id));
        std::fs::write(&path, serde_json::to_string_pretty(&fixture).expect("json"))
            .expect("write the fixture");
        println!("{:>34} -> {}  {}", case.id, reply.status, path.display());
    }
}

async fn send(h: &support::Harness, case: &Case) -> Reply {
    let headers: Vec<(&str, &str)> = case
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    h.call_as(
        case.subject.as_deref(),
        case.method.clone(),
        &case.path,
        case.body.clone(),
        &headers,
    )
    .await
}

async fn prime(h: &support::Harness, earlier: &[Case]) {
    // `ghost` is granted and does not exist: a grant is a tuple, not a row, so a 404 fixture can
    // show the catalog answering "no such namespace" to a caller that *is* authorized.
    for namespace in ["main", "copy", "empty", "ghost"] {
        grant_owner_everything(h, namespace);
    }
    for table in ["t1", "t1_renamed", "t1_copy", "scratch", "ghost"] {
        h.grant_table("main", table);
        h.grant_table("copy", table);
        h.grant_table("ghost", table);
    }
    for earlier in earlier {
        let _ = send(h, earlier).await;
    }
}

fn render(case: &Case, reply: &Reply) -> Value {
    let method = case.method.as_str();
    let mut fixture = json!({
        "route": case.id,
        "contract": case.contract,
        "method": method,
        "path": case.path,
        "response": {
            "status": reply.status,
            "body": reply.body,
        },
    });
    let mut headers: std::collections::BTreeMap<String, String> =
        case.headers.iter().cloned().collect();
    if let Some(subject) = &case.subject {
        if subject != OWNER {
            headers.insert("x-iceberg-principal".to_string(), subject.clone());
        }
    }
    if !headers.is_empty() {
        fixture["headers"] = json!(headers);
    }
    if let Some(body) = &case.body {
        fixture["request"] = body.clone();
    }
    if !case.volatile.is_empty() {
        // A vended capability's value is not committed: the *field* is what the contract fixes, and
        // the fixture records that it is there with the right type. (`/metadata/table-uuid` keeps
        // its generated value, which is a uuid and not a secret.)
        for pointer in &case.volatile {
            if pointer != "/metadata/table-uuid" {
                if let Some(slot) = pointer_get_mut(&mut fixture["response"]["body"], pointer) {
                    *slot = json!("<vended-capability>");
                }
            }
        }
        fixture["response"]["volatile"] = json!(case.volatile);
    }
    fixture
}

/// Resolve one RFC 6901 JSON Pointer inside a value.
fn pointer_get_mut<'a>(value: &'a mut Value, pointer: &str) -> Option<&'a mut Value> {
    let mut cur = value;
    for token in pointer.trim_start_matches('/').split('/') {
        cur = match cur {
            Value::Array(items) => items.get_mut(token.parse::<usize>().ok()?)?,
            Value::Object(map) => map.get_mut(token)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn table_schema() -> Value {
    json!({
        "type": "struct",
        "schema-id": 0,
        "fields": [
            { "id": 1, "name": "id", "required": true, "type": "long" },
            { "id": 2, "name": "data", "required": false, "type": "string" }
        ]
    })
}

fn ns_path() -> String {
    format!("/v1/{WAREHOUSE}/namespaces")
}

fn tables_path(namespace: &str) -> String {
    format!("/v1/{WAREHOUSE}/namespaces/{namespace}/tables")
}

fn table_path(namespace: &str, table: &str) -> String {
    format!("{}/{}", tables_path(namespace), table)
}

/// The address a table's document version is published at — the same derivation the catalog uses,
/// so the register fixture names a document that really exists.
fn metadata_location(namespace: &str, table: &str, version: i64) -> String {
    let profile = support::profile();
    iotadb_catalog::CatalogState::metadata_location(
        &profile,
        WAREHOUSE,
        &[namespace.to_string()],
        table,
        version,
    )
}

/// The scenario, in replay order. Each entry is one fixture.
#[allow(clippy::too_many_lines)]
fn scenario() -> Vec<Case> {
    vec![
        case("config.get", "config.get", Method::GET, "/v1/config".into()),
        Case {
            body: Some(json!({ "namespace": ["main"], "properties": { "owner": "ann" } })),
            ..case(
                "namespaces.create",
                "namespaces.create",
                Method::POST,
                ns_path(),
            )
        },
        Case {
            body: Some(json!({ "namespace": ["copy"] })),
            ..case(
                "namespaces.create.copy",
                "namespaces.create",
                Method::POST,
                ns_path(),
            )
        },
        Case {
            body: Some(json!({ "namespace": ["empty"] })),
            ..case(
                "namespaces.create.empty",
                "namespaces.create",
                Method::POST,
                ns_path(),
            )
        },
        case("namespaces.list", "namespaces.list", Method::GET, ns_path()),
        case(
            "namespaces.load",
            "namespaces.load",
            Method::GET,
            format!("{}/main", ns_path()),
        ),
        case(
            "namespaces.exists",
            "namespaces.exists",
            Method::HEAD,
            format!("{}/main", ns_path()),
        ),
        Case {
            body: Some(json!({ "updates": { "team": "lake" }, "removals": ["owner"] })),
            ..case(
                "namespaces.update_properties",
                "namespaces.update_properties",
                Method::POST,
                format!("{}/main/properties", ns_path()),
            )
        },
        Case {
            body: Some(json!({ "name": "t1", "schema": table_schema() })),
            volatile: vec!["/metadata/table-uuid".into()],
            ..case(
                "tables.create",
                "tables.create",
                Method::POST,
                tables_path("main"),
            )
        },
        case(
            "tables.list",
            "tables.list",
            Method::GET,
            tables_path("main"),
        ),
        Case {
            volatile: vec!["/metadata/table-uuid".into()],
            ..case(
                "tables.load",
                "tables.load",
                Method::GET,
                table_path("main", "t1"),
            )
        },
        case(
            "tables.exists",
            "tables.exists",
            Method::HEAD,
            table_path("main", "t1"),
        ),
        // `assert-current-schema-id` rather than `assert-table-uuid`: the uuid is the one field the
        // pinned crate mints, so a requirement on it would not be reproducible in a fixture. The
        // field name is the pinned crate's (`current-schema-id`), which is what the wire carries.
        Case {
            body: Some(json!({
                "requirements": [{ "type": "assert-current-schema-id", "current-schema-id": 0 }],
                "updates": [{ "action": "set-properties", "updates": { "comment": "hello" } }],
            })),
            volatile: vec!["/metadata/table-uuid".into()],
            ..case(
                "tables.commit",
                "tables.commit",
                Method::POST,
                table_path("main", "t1"),
            )
        },
        Case {
            headers: vec![(
                "x-iceberg-access-delegation".into(),
                "vended-credentials".into(),
            )],
            volatile: vec![
                "/metadata/table-uuid".into(),
                "/storage-credentials/0/config/s3.access-key-id".into(),
                "/storage-credentials/0/config/s3.secret-access-key".into(),
            ],
            ..case(
                "tables.load.vended",
                "tables.load",
                Method::GET,
                table_path("main", "t1"),
            )
        },
        Case {
            volatile: vec![
                "/storage-credentials/0/config/s3.access-key-id".into(),
                "/storage-credentials/0/config/s3.secret-access-key".into(),
            ],
            ..case(
                "tables.credentials",
                "tables.credentials",
                Method::GET,
                format!("{}/credentials", table_path("main", "t1")),
            )
        },
        Case {
            body: Some(json!({
                "name": "t1_copy",
                "metadata-location": metadata_location("main", "t1", 1),
            })),
            volatile: vec!["/metadata/table-uuid".into()],
            ..case(
                "tables.register",
                "tables.register",
                Method::POST,
                format!("{}/copy/register", ns_path()),
            )
        },
        Case {
            body: Some(json!({
                "source": { "namespace": ["main"], "name": "t1" },
                "destination": { "namespace": ["main"], "name": "t1_renamed" }
            })),
            ..case(
                "tables.rename",
                "tables.rename",
                Method::POST,
                format!("/v1/{WAREHOUSE}/tables/rename"),
            )
        },
        Case {
            body: Some(json!({ "name": "scratch", "schema": table_schema() })),
            volatile: vec!["/metadata/table-uuid".into()],
            ..case(
                "tables.create.scratch",
                "tables.create",
                Method::POST,
                tables_path("main"),
            )
        },
        case(
            "tables.drop",
            "tables.drop",
            Method::DELETE,
            table_path("main", "scratch"),
        ),
        case(
            "namespaces.drop",
            "namespaces.drop",
            Method::DELETE,
            format!("{}/empty", ns_path()),
        ),
        // ── the refusals: the same routes, the answer they refuse with ──
        Case {
            subject: Some("user:bob".into()),
            ..case(
                "namespaces.list.forbidden",
                "namespaces.list",
                Method::GET,
                ns_path(),
            )
        },
        case(
            "namespaces.load.not-found",
            "namespaces.load",
            Method::GET,
            format!("{}/ghost", ns_path()),
        ),
        Case {
            body: Some(json!({ "name": "t1_renamed", "schema": table_schema() })),
            ..case(
                "tables.create.conflict",
                "tables.create",
                Method::POST,
                tables_path("main"),
            )
        },
        case(
            "tables.load.not-found",
            "tables.load",
            Method::GET,
            table_path("main", "ghost"),
        ),
        case(
            "namespaces.drop.not-empty",
            "namespaces.drop",
            Method::DELETE,
            format!("{}/main", ns_path()),
        ),
    ]
}

/// Kept so the module compiles if the warehouse root constant moves out of `support`.
#[allow(dead_code)]
const ROOT: &str = WAREHOUSE_ROOT;

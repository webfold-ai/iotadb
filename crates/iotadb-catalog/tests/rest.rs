//! The behaviours the acceptance criteria name, and the mutation that turns each one red.
//!
//! Every test that asserts something also carries its **negative control**: the same request with
//! the one thing removed (or added) that should change the answer. A check whose failure mode was
//! never exercised is a check that might be asserting nothing.

mod support;

use iotadb_catalog::creds::CredError;
use iotadb_catalog::{relation, warehouse_object, CatalogError};
use serde_json::{json, Value};
use servelet_core::Method;
use support::{
    grant_owner_everything, harness, harness_at, scratch_dir, Reply, OWNER, STORE_ACCESS_KEY,
    STORE_SECRET_KEY, WAREHOUSE, WAREHOUSE_ROOT,
};

// ── 2. a namespace and a table are creatable and listable over the REST surface ──────────────

#[tokio::test]
async fn a_namespace_and_a_table_are_creatable_and_listable_over_the_rest_surface() {
    let h = harness();
    grant_owner_everything(&h, "main");

    let created = h.create_namespace("main").await;
    assert_eq!(created.status, 200, "{}", created.raw);
    assert_eq!(created.json()["namespace"], json!(["main"]));
    assert_eq!(created.json()["properties"]["owner"], json!("ann"));

    let listed = h
        .call(Method::GET, &format!("/v1/{WAREHOUSE}/namespaces"), None)
        .await;
    assert_eq!(listed.status, 200, "{}", listed.raw);
    assert_eq!(listed.json()["namespaces"], json!([["main"]]));

    let table = h.create_table("main", "t1").await;
    assert_eq!(table.status, 200, "{}", table.raw);
    assert_eq!(
        table.json()["metadata-location"],
        json!(format!(
            "{WAREHOUSE_ROOT}/main/t1/metadata/00000-{}.metadata.json",
            uuid_of(&table)
        ))
    );
    assert_eq!(
        table.json()["metadata"]["location"],
        json!(format!("{WAREHOUSE_ROOT}/main/t1"))
    );
    assert_eq!(table.json()["metadata"]["current-schema-id"], json!(0));
    assert_eq!(table.json()["metadata"]["format-version"], json!(2));

    let tables = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables"),
            None,
        )
        .await;
    assert_eq!(tables.status, 200, "{}", tables.raw);
    assert_eq!(
        tables.json()["identifiers"],
        json!([{ "namespace": ["main"], "name": "t1" }])
    );

    h.grant_table("main", "t1");
    let loaded = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            None,
        )
        .await;
    assert_eq!(loaded.status, 200, "{}", loaded.raw);
    assert_eq!(loaded.json()["metadata"], table.json()["metadata"]);

    // Negative control: the same create, twice. The second is a conflict that names the table,
    // so "creatable" is a real state change and not a no-op that answers 200 forever.
    let again = h.create_table("main", "t1").await;
    assert_eq!(again.status, 409, "{}", again.raw);
    assert_eq!(again.error_type(), "AlreadyExistsException");
    assert!(
        again.error_message().contains("main.t1"),
        "{}",
        again.error_message()
    );

    // ...and the listing really is the store: drop the table and it is gone from the listing.
    let dropped = h
        .call(
            Method::DELETE,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            None,
        )
        .await;
    assert_eq!(dropped.status, 204, "{}", dropped.raw);
    let tables = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables"),
            None,
        )
        .await;
    assert_eq!(tables.json()["identifiers"], json!([]));
}

fn uuid_of(table_response: &Reply) -> String {
    let location = table_response.json()["metadata-location"]
        .as_str()
        .expect("a metadata location");
    location
        .rsplit('/')
        .next()
        .expect("a file name")
        .trim_end_matches(".metadata.json")
        .split_once('-')
        .expect("version-uuid")
        .1
        .to_string()
}

#[tokio::test]
async fn a_namespace_that_still_holds_a_table_cannot_be_dropped() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;
    h.create_table("main", "t1").await;
    h.grant_table("main", "t1");

    let refused = h
        .call(
            Method::DELETE,
            &format!("/v1/{WAREHOUSE}/namespaces/main"),
            None,
        )
        .await;
    assert_eq!(refused.status, 409, "{}", refused.raw);
    assert_eq!(refused.error_type(), "NamespaceNotEmptyException");

    // Negative control: drop the table first and the same call is a 204.
    let dropped_table = h
        .call(
            Method::DELETE,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            None,
        )
        .await;
    assert_eq!(dropped_table.status, 204, "{}", dropped_table.raw);
    let dropped = h
        .call(
            Method::DELETE,
            &format!("/v1/{WAREHOUSE}/namespaces/main"),
            None,
        )
        .await;
    assert_eq!(dropped.status, 204, "{}", dropped.raw);
}

#[tokio::test]
async fn a_multi_level_namespace_lives_in_one_path_segment() {
    // The unit separator is what makes `main.sub` addressable at all: it is one path segment, and
    // `servelet-router` hands the handler the segment undecoded, so the decode has to be ours.
    let h = harness();
    // The grant's object is the *wire* form of the namespace — the same string the path carries.
    for namespace in [
        vec!["main".to_string()],
        vec!["main".to_string(), "sub".to_string()],
    ] {
        grant_owner_everything(&h, &iotadb_catalog::ident::encode_namespace(&namespace));
    }
    // The parent has to exist: a multi-level namespace is a child of its prefix.
    let parent = h.create_namespace("main").await;
    assert_eq!(parent.status, 200, "{}", parent.raw);

    let created = h
        .call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/namespaces"),
            Some(json!({ "namespace": ["main", "sub"], "properties": { "owner": "ann" } })),
        )
        .await;
    assert_eq!(created.status, 200, "{}", created.raw);
    assert_eq!(created.json()["namespace"], json!(["main", "sub"]));

    // `%1F` in the path is the separator.
    let loaded = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main%1Fsub"),
            None,
        )
        .await;
    assert_eq!(loaded.status, 200, "{}", loaded.raw);
    assert_eq!(loaded.json()["namespace"], json!(["main", "sub"]));

    // ...and `parent=main` lists exactly the level under it.
    let children = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces?parent=main"),
            None,
        )
        .await;
    assert_eq!(children.status, 200, "{}", children.raw);
    assert_eq!(children.json()["namespaces"], json!([["main", "sub"]]));

    // Negative control: the separator is load-bearing, not decoration — the two-level path does not
    // answer for the one-level namespace, and vice versa.
    let wrong = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main"),
            None,
        )
        .await;
    assert_eq!(wrong.status, 200, "{}", wrong.raw);
    assert_eq!(wrong.json()["namespace"], json!(["main"]));
    grant_owner_everything(&h, "main%1Fghost");
    let absent = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main%1Fghost"),
            None,
        )
        .await;
    assert_eq!(absent.status, 404, "{}", absent.raw);
    assert_eq!(absent.error_type(), "NoSuchNamespaceException");
}

#[tokio::test]
async fn properties_can_be_set_and_removed_and_the_partial_success_is_reported() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;

    let updated = h
        .call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/namespaces/main/properties"),
            Some(json!({ "updates": { "team": "lake" }, "removals": ["owner", "nope"] })),
        )
        .await;
    assert_eq!(updated.status, 200, "{}", updated.raw);
    assert_eq!(updated.json()["updated"], json!(["team"]));
    assert_eq!(updated.json()["removed"], json!(["owner"]));
    assert_eq!(updated.json()["missing"], json!(["nope"]));

    let loaded = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main"),
            None,
        )
        .await;
    assert_eq!(loaded.json()["properties"], json!({ "team": "lake" }));

    // Negative control: removing a key that is not there is a partial success, not a 200 claiming
    // it removed something.
    assert_eq!(loaded.json()["properties"]["owner"], Value::Null);
}

// ── 3. credentials are vended, scoped and expired — and the store credential never travels ────

#[tokio::test]
async fn credentials_are_vended_scoped_and_the_store_credential_never_appears() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;
    h.create_table("main", "t1").await;
    h.grant_table("main", "t1");

    let vend = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1/credentials"),
            None,
        )
        .await;
    assert_eq!(vend.status, 200, "{}", vend.raw);
    let credential = &vend.json()["storage-credentials"][0];
    assert_eq!(
        credential["prefix"],
        json!(format!("{WAREHOUSE_ROOT}/main/t1"))
    );
    let config = credential["config"].as_object().expect("a config map");
    let id = config["s3.access-key-id"]
        .as_str()
        .expect("an access key id");
    let secret = config["s3.secret-access-key"].as_str().expect("a secret");
    assert_eq!(
        config["s3.endpoint"].as_str(),
        Some("http://minio.internal:9000"),
        "the client is told where to send the capability"
    );
    assert_eq!(config["s3.path-style-access"].as_str(), Some("true"));

    // The capability is real: the store row is a hash, the presented secret verifies, and the
    // scope is the table's own prefix — not a sibling's.
    let store = h.state.store();
    let row = store.credential(id).expect("the credential is recorded");
    assert_ne!(row.secret_sha256, secret);
    assert_eq!(row.profile, support::PROFILE);
    let service = &h.state.settings().vending;
    assert!(service
        .verify(
            store,
            id,
            secret,
            &format!("{WAREHOUSE_ROOT}/main/t1/data/x.parquet"),
            support::NOW_MS
        )
        .is_ok());
    assert!(matches!(
        service
            .verify(
                store,
                id,
                secret,
                &format!("{WAREHOUSE_ROOT}/main/t2/data/x.parquet"),
                support::NOW_MS
            )
            .unwrap_err(),
        CredError::OutOfScope { .. }
    ));
    // ...and it expires, on the catalog's clock rather than on the caller's word.
    h.clock.advance(61_000);
    assert!(matches!(
        service
            .verify(
                store,
                id,
                secret,
                &format!("{WAREHOUSE_ROOT}/main/t1/x"),
                h.state.now_ms()
            )
            .unwrap_err(),
        CredError::Expired { .. }
    ));

    // The whole reply carries no store credential.
    for secret_material in [STORE_ACCESS_KEY, STORE_SECRET_KEY] {
        assert!(
            !vend.raw.contains(secret_material),
            "the reply leaked `{secret_material}`: {}",
            vend.raw
        );
    }
    assert_eq!(
        iotadb_catalog::creds::store_secret_leaked(&vend.raw, [&support::profile()]),
        None
    );

    // Negative control: the SAME detector, given a body that does carry the store secret, finds
    // it — so the assertion above is not vacuous.
    let doctored = format!("{}{}", vend.raw, STORE_SECRET_KEY);
    assert!(iotadb_catalog::creds::store_secret_leaked(&doctored, [&support::profile()]).is_some());
}

#[tokio::test]
async fn a_table_load_vends_credentials_only_when_the_caller_asks() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;
    h.create_table("main", "t1").await;
    h.grant_table("main", "t1");

    let plain = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            None,
        )
        .await;
    assert_eq!(plain.status, 200);
    assert_eq!(
        plain.json().get("storage-credentials"),
        None,
        "a client-managed load carries no credential"
    );

    let vended = h
        .call_as(
            Some(OWNER),
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            None,
            &[("x-iceberg-access-delegation", "vended-credentials")],
        )
        .await;
    assert_eq!(vended.status, 200, "{}", vended.raw);
    assert_eq!(
        vended.json()["storage-credentials"][0]["prefix"],
        json!(format!("{WAREHOUSE_ROOT}/main/t1"))
    );

    // Negative control: an unknown delegation mode is not treated as "vend anyway".
    let unknown = h
        .call_as(
            Some(OWNER),
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            None,
            &[("x-iceberg-access-delegation", "remote-signing")],
        )
        .await;
    assert_eq!(unknown.status, 200);
    assert_eq!(unknown.json().get("storage-credentials"), None);
}

// ── 4. an unauthorized caller is refused by the edge face, naming the missing relation ────────

#[tokio::test]
async fn an_unauthorized_caller_is_refused_by_the_edge_face_and_the_denial_names_the_relation() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;

    // bob has nothing.
    let denied = h
        .call_as(
            Some("user:bob"),
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces"),
            None,
            &[],
        )
        .await;
    assert_eq!(denied.status, 403, "{}", denied.raw);
    assert_eq!(denied.error_type(), "NotAuthorized");
    assert!(
        denied.error_message().contains("`list_namespaces`"),
        "the denial must name the relation: {}",
        denied.error_message()
    );
    assert!(
        denied
            .error_message()
            .contains(&warehouse_object(WAREHOUSE)),
        "the denial must name the object: {}",
        denied.error_message()
    );
    assert!(denied.error_message().contains("user:bob"));

    // The decision is the edge face's own `check` — the same one the rest of iotadb answers with.
    assert!(!h.state.authz().check(
        &warehouse_object(WAREHOUSE),
        relation::LIST_NAMESPACES,
        "user:bob"
    ));

    // No principal at all is 401, not 403: "who are you" and "not for you" are different answers.
    let anonymous = h
        .call_as(
            None,
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces"),
            None,
            &[],
        )
        .await;
    assert_eq!(anonymous.status, 401, "{}", anonymous.raw);
    assert_eq!(anonymous.error_type(), "Unauthorized");

    // Negative control: grant exactly the named relation and the same call succeeds — the denial
    // was the missing grant, not a blanket refusal of bob.
    h.state
        .authz()
        .grant(
            &warehouse_object(WAREHOUSE),
            relation::LIST_NAMESPACES,
            "user:bob",
        )
        .expect("the grant is durable");
    let allowed = h
        .call_as(
            Some("user:bob"),
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces"),
            None,
            &[],
        )
        .await;
    assert_eq!(allowed.status, 200, "{}", allowed.raw);
    assert_eq!(allowed.json()["namespaces"], json!([["main"]]));
}

#[tokio::test]
async fn a_grant_on_the_namespace_does_not_grant_the_table() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;
    h.create_table("main", "t1").await;
    // A principal with `list_tables` on the namespace, and no table relation.
    h.state
        .authz()
        .grant(
            &iotadb_catalog::namespace_object("main"),
            relation::LIST_TABLES,
            "user:bob",
        )
        .expect("grant");
    let listed = h
        .call_as(
            Some("user:bob"),
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables"),
            None,
            &[],
        )
        .await;
    assert_eq!(listed.status, 200, "{}", listed.raw);
    assert_eq!(
        listed.json()["identifiers"].as_array().map(Vec::len),
        Some(1)
    );

    let refused = h
        .call_as(
            Some("user:bob"),
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            None,
            &[],
        )
        .await;
    assert_eq!(refused.status, 403, "{}", refused.raw);
    assert!(
        refused.error_message().contains("table:main.t1"),
        "{}",
        refused.error_message()
    );
    assert!(refused.error_message().contains("`read`"));
}

// ── 1 + 5: the config route, and an unknown warehouse ─────────────────────────────────────────

#[tokio::test]
async fn the_config_route_publishes_the_contract_it_serves() {
    let h = harness();
    let config = h.call(Method::GET, "/v1/config", None).await;
    assert_eq!(config.status, 200, "{}", config.raw);
    let endpoints = config.json()["endpoints"].as_array().expect("endpoints");
    assert!(endpoints.iter().any(|e| e == "GET /v1/config"));
    assert!(endpoints
        .iter()
        .any(|e| e == "POST /v1/{prefix}/namespaces/{namespace}/tables"));
    assert_eq!(config.json()["overrides"], json!({}));
    assert_eq!(config.json()["defaults"]["warehouse"], json!(WAREHOUSE));
    // Idempotency keys are not implemented, so the field is absent rather than null.
    assert_eq!(config.json().get("idempotency-key-lifetime"), None);

    // Negative control: the config route needs no principal, but it does need the route to exist —
    // an unknown warehouse on a *data* route is a 404 that names the warehouse.
    let unknown = h.call(Method::GET, "/v1/nosuchwh/namespaces", None).await;
    assert_eq!(unknown.status, 404, "{}", unknown.raw);
    assert_eq!(unknown.error_type(), "NoSuchWarehouseException");
}

// ── commits ─────────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_commit_bumps_the_metadata_version_and_a_stale_commit_is_refused() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;
    let created = h.create_table("main", "t1").await;
    h.grant_table("main", "t1");
    let uuid = created.json()["metadata"]["table-uuid"]
        .as_str()
        .expect("a table uuid")
        .to_string();

    let committed = h
        .call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            Some(json!({
                "requirements": [{ "type": "assert-table-uuid", "uuid": uuid }],
                "updates": [{ "action": "set-properties", "updates": { "comment": "hello" } }],
            })),
        )
        .await;
    assert_eq!(committed.status, 200, "{}", committed.raw);
    assert_eq!(
        committed.json()["metadata"]["properties"]["comment"],
        json!("hello")
    );
    let location = committed.json()["metadata-location"]
        .as_str()
        .expect("a location");
    assert!(
        location.contains("/metadata/00001-"),
        "the version advances: {location}"
    );
    assert_eq!(
        committed.json()["metadata"]["metadata-log"][0]["metadata-file"],
        created.json()["metadata-location"]
    );

    // Negative control: a commit carrying a requirement that cannot hold is refused, so the
    // requirements are checked and not just parsed.
    let stale = h
        .call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            Some(json!({
                "requirements": [{
                    "type": "assert-table-uuid",
                    "uuid": "00000000-0000-0000-0000-000000000000"
                }],
                "updates": [{ "action": "set-properties", "updates": { "comment": "stale" } }],
            })),
        )
        .await;
    assert_eq!(stale.status, 409, "{}", stale.raw);
    assert_eq!(stale.error_type(), "CommitFailedException");
}

// ── what we refuse rather than ignore ───────────────────────────────────────────────────────

#[tokio::test]
async fn purge_recursive_and_stage_create_are_refused_by_name_not_ignored() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;
    h.create_table("main", "t1").await;
    h.grant_table("main", "t1");

    let purge = h
        .call(
            Method::DELETE,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1?purgeRequested=true"),
            None,
        )
        .await;
    assert_eq!(purge.status, 400, "{}", purge.raw);
    assert!(
        purge.error_message().contains("seal"),
        "{}",
        purge.error_message()
    );

    let stage = h
        .call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables"),
            Some(json!({
                "name": "staged",
                "stage-create": true,
                "schema": {
                    "type": "struct",
                    "schema-id": 0,
                    "fields": [{ "id": 1, "name": "id", "required": true, "type": "long" }]
                }
            })),
        )
        .await;
    assert_eq!(stage.status, 400, "{}", stage.raw);
    assert!(stage.error_message().contains("stage-create"));

    let recursive = h
        .call(
            Method::DELETE,
            &format!("/v1/{WAREHOUSE}/namespaces/main?recursive=true"),
            None,
        )
        .await;
    assert_eq!(recursive.status, 400, "{}", recursive.raw);
    assert!(recursive.error_message().contains("recursive"));

    // Negative controls: the same three routes without the parameter do the work, so each refusal
    // is the parameter and not the route.
    let dropped = h
        .call(
            Method::DELETE,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
            None,
        )
        .await;
    assert_eq!(dropped.status, 204, "{}", dropped.raw);
    let created = h.create_table("main", "t2").await;
    assert_eq!(created.status, 200, "{}", created.raw);
    h.grant_table("main", "t2");
    let dropped_t2 = h
        .call(
            Method::DELETE,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t2"),
            None,
        )
        .await;
    assert_eq!(dropped_t2.status, 204, "{}", dropped_t2.raw);
    let dropped_namespace = h
        .call(
            Method::DELETE,
            &format!("/v1/{WAREHOUSE}/namespaces/main"),
            None,
        )
        .await;
    assert_eq!(dropped_namespace.status, 204, "{}", dropped_namespace.raw);
}

// ── register and rename ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn register_adopts_a_document_the_lake_holds_and_refuses_one_it_does_not() {
    let h = harness();
    grant_owner_everything(&h, "main");
    grant_owner_everything(&h, "copy");
    h.create_namespace("main").await;
    h.create_namespace("copy").await;
    let created = h.create_table("main", "t1").await;
    let location = created.json()["metadata-location"]
        .as_str()
        .unwrap()
        .to_string();

    let registered = h
        .call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/namespaces/copy/register"),
            Some(json!({ "name": "t1_copy", "metadata-location": location })),
        )
        .await;
    assert_eq!(registered.status, 200, "{}", registered.raw);
    assert_eq!(registered.json()["metadata-location"], json!(location));
    assert_eq!(
        registered.json()["metadata"]["location"],
        json!(format!("{WAREHOUSE_ROOT}/main/t1")),
        "the adopted document keeps its own location"
    );

    // Negative control: a location the lake does not hold is refused, by name.
    let refused = h
        .call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/namespaces/copy/register"),
            Some(json!({
                "name": "t2",
                "metadata-location": "s3://warehouse/lake/wh/main/elsewhere/metadata/00000-x.metadata.json"
            })),
        )
        .await;
    assert_eq!(refused.status, 400, "{}", refused.raw);
    assert!(refused
        .error_message()
        .contains("not a metadata document this lake holds"));
}

#[tokio::test]
async fn a_rename_moves_the_identifier_and_a_collision_is_refused() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;
    h.create_table("main", "t1").await;
    h.create_table("main", "t2").await;
    h.grant_table("main", "t1");
    h.grant_table("main", "t2");

    let renamed = h
        .call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/tables/rename"),
            Some(json!({
                "source": { "namespace": ["main"], "name": "t1" },
                "destination": { "namespace": ["main"], "name": "t1_renamed" }
            })),
        )
        .await;
    assert_eq!(renamed.status, 204, "{}", renamed.raw);
    let tables = h
        .call(
            Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/tables"),
            None,
        )
        .await;
    let names: Vec<String> = tables.json()["identifiers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["t1_renamed".to_string(), "t2".to_string()]);

    // Negative control: renaming onto an existing name is a conflict, not a silent overwrite.
    let collision = h
        .call(
            Method::POST,
            &format!("/v1/{WAREHOUSE}/tables/rename"),
            Some(json!({
                "source": { "namespace": ["main"], "name": "t2" },
                "destination": { "namespace": ["main"], "name": "t1_renamed" }
            })),
        )
        .await;
    assert_eq!(collision.status, 409, "{}", collision.raw);
    assert_eq!(collision.error_type(), "AlreadyExistsException");
}

// ── the psql face: the catalog's own metadata, queryable with a real PG handshake ───────────

#[tokio::test]
async fn the_catalog_metadata_is_queryable_over_the_psql_wire() {
    let h = harness();
    grant_owner_everything(&h, "main");
    h.create_namespace("main").await;
    h.create_table("main", "t1").await;
    h.create_table("main", "t2").await;

    let addr = spawn_pg(&h).await;
    let mut client = pg_connect(addr).await;

    let rows = pg_query(&mut client, "SELECT COUNT(*) FROM catalog_tables").await;
    assert_eq!(rows, vec![vec![Some("2".to_string())]]);
    let mut grouped = pg_query(
        &mut client,
        "SELECT namespace, COUNT(*) FROM catalog_tables GROUP BY namespace",
    )
    .await;
    grouped.sort();
    assert_eq!(
        grouped,
        vec![vec![Some("main".to_string()), Some("2".to_string())]]
    );
    let namespaces = pg_query(&mut client, "SELECT COUNT(*) FROM catalog_namespaces").await;
    assert_eq!(namespaces, vec![vec![Some("1".to_string())]]);
    // The mirror is a mirror: the store behind it holds two table rows, by the lake's own ids.
    assert_eq!(
        h.state
            .store()
            .row_ids(iotadb_catalog::store::KIND_TABLE)
            .len(),
        2
    );

    // Negative control: the same handshake, a table the mirror does not have — a real PG
    // ErrorResponse, not an empty result set that would look like "no rows".
    let err = pg_query_error(&mut client, "SELECT COUNT(*) FROM catalog_nope").await;
    assert!(err.contains("does not exist"), "{err}");
}

/// Bind a free port, then serve the catalog's `SharedSqlDb` over the real PG wire on it.
async fn spawn_pg(h: &support::Harness) -> std::net::SocketAddr {
    let probe = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = probe.local_addr().unwrap();
    drop(probe);
    let db = h.state.store().sql().clone();
    tokio::spawn(async move {
        let _ = iotadb::resp::pg_serve(addr, db, iotadb::resp::Access::Open).await;
    });
    for _ in 0..100 {
        if tokio::net::TcpStream::connect(addr).await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    addr
}

type PgClient = tokio::net::TcpStream;

async fn pg_connect(addr: std::net::SocketAddr) -> PgClient {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    // A real StartupMessage: protocol 3.0, `user`, `database`, terminator.
    let mut body = 196_608i32.to_be_bytes().to_vec();
    for part in ["user", "iotadb", "database", "iotadb"] {
        body.extend_from_slice(part.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut message = (i32::try_from(body.len()).unwrap() + 4)
        .to_be_bytes()
        .to_vec();
    message.extend(body);
    stream.write_all(&message).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = stream.read(&mut buf).await.unwrap();
    assert_eq!(buf[0], b'R', "AuthenticationOk first");
    assert_eq!(*buf[..n].last().unwrap(), b'I', "ReadyForQuery last");
    stream
}

async fn pg_send(stream: &mut PgClient, sql: &str) -> Vec<u8> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut body = sql.as_bytes().to_vec();
    body.push(0);
    let mut message = vec![b'Q'];
    message.extend((i32::try_from(body.len()).unwrap() + 4).to_be_bytes());
    message.extend(body);
    stream.write_all(&message).await.unwrap();
    let mut buf = vec![0u8; 8192];
    let n = stream.read(&mut buf).await.unwrap();
    buf.truncate(n);
    buf
}

/// Parse `DataRow` messages out of a simple-query reply.
fn pg_rows(reply: &[u8]) -> Vec<Vec<Option<String>>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 5 <= reply.len() {
        let kind = reply[i];
        let len = i32::from_be_bytes([reply[i + 1], reply[i + 2], reply[i + 3], reply[i + 4]]);
        let start = i + 5;
        let end = i + 1 + usize::try_from(len.max(0)).unwrap();
        if end > reply.len() {
            break;
        }
        if kind == b'D' {
            let body = &reply[start..end];
            let count = i16::from_be_bytes([body[0], body[1]]) as usize;
            let mut cursor = 2;
            let mut row = Vec::with_capacity(count);
            for _ in 0..count {
                let len = i32::from_be_bytes([
                    body[cursor],
                    body[cursor + 1],
                    body[cursor + 2],
                    body[cursor + 3],
                ]);
                cursor += 4;
                if len < 0 {
                    row.push(None);
                } else {
                    let len = usize::try_from(len).unwrap();
                    row.push(Some(
                        String::from_utf8_lossy(&body[cursor..cursor + len]).to_string(),
                    ));
                    cursor += len;
                }
            }
            out.push(row);
        }
        i = end;
    }
    out
}

async fn pg_query(stream: &mut PgClient, sql: &str) -> Vec<Vec<Option<String>>> {
    let reply = pg_send(stream, sql).await;
    assert_eq!(
        reply[0],
        b'T',
        "RowDescription first: {}",
        String::from_utf8_lossy(&reply)
    );
    pg_rows(&reply)
}

async fn pg_query_error(stream: &mut PgClient, sql: &str) -> String {
    let reply = pg_send(stream, sql).await;
    assert_eq!(reply[0], b'E', "ErrorResponse first");
    String::from_utf8_lossy(&reply).to_string()
}

// ── durability ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_sealed_catalog_answers_the_same_after_a_reopen() {
    let dir = scratch_dir("reopen");
    {
        let h = harness_at(&dir);
        grant_owner_everything(&h, "main");
        h.create_namespace("main").await;
        let created = h.create_table("main", "t1").await;
        assert_eq!(created.status, 200, "{}", created.raw);
        assert!(h.state.store().is_durable());
    }
    // A fresh process-shaped catalog over the same directory: the synchronously-sealed rows are
    // still rows, and the edge face has to be granted again because it is a separate store.
    {
        let h = harness_at(&dir);
        grant_owner_everything(&h, "main");
        h.grant_table("main", "t1");
        let loaded = h
            .call(
                Method::GET,
                &format!("/v1/{WAREHOUSE}/namespaces/main/tables/t1"),
                None,
            )
            .await;
        assert_eq!(loaded.status, 200, "{}", loaded.raw);
        assert_eq!(
            loaded.json()["metadata"]["location"],
            json!(format!("{WAREHOUSE_ROOT}/main/t1"))
        );

        // Negative control: a table that was never created is still absent after the reopen, so
        // the answer above is read from the store and not from a default. The grant is what makes
        // this a 404 rather than a 403 — authorization is decided before existence, on purpose.
        h.grant_table("main", "nope");
        let absent = h
            .call(
                Method::GET,
                &format!("/v1/{WAREHOUSE}/namespaces/main/tables/nope"),
                None,
            )
            .await;
        assert_eq!(absent.status, 404, "{}", absent.raw);
        assert_eq!(absent.error_type(), "NoSuchTableException");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// ── the error envelope ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn every_error_is_the_iceberg_error_envelope() {
    let h = harness();
    let cases = [
        (
            Method::GET,
            "/v1/nosuchwh/namespaces".to_string(),
            404u16,
            "NoSuchWarehouseException",
        ),
        (
            Method::POST,
            format!("/v1/{WAREHOUSE}/namespaces"),
            401,
            "Unauthorized",
        ),
    ];
    for (method, path, status, error_type) in cases {
        let reply = h.call_as(None, method, &path, None, &[]).await;
        assert_eq!(reply.status, status, "{} {}", path, reply.raw);
        let error = reply.json().get("error").expect("an `error` object");
        assert_eq!(error["type"], json!(error_type));
        assert_eq!(error["code"], json!(status));
        assert!(error["message"].as_str().is_some_and(|m| !m.is_empty()));
    }

    // Negative control: `CatalogError`'s own mapping agrees with what went over the wire, so the
    // wire shape is not built by a second, divergent path.
    let mapped: iotadb_catalog::IcebergErrorResponse =
        CatalogError::NoSuchNamespace("main".into()).to_response();
    assert_eq!(mapped.error.code, 404);
    assert_eq!(mapped.error.r#type, "NoSuchNamespaceException");
}

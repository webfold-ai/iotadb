//! Conformance: the routes and the payloads, held against the pinned revision.
//!
//! The fixtures in `tests/fixtures/` are one request/response pair per route, generated from a live
//! catalog by `examples/dump_fixtures.rs`. This file is what makes them **evidence**:
//!
//! 1. every fixture is replayed against a **fresh** server, and the answer is compared to the
//!    fixture **field by field** (an added field is a mismatch too, not just a missing one);
//! 2. every deep document in every body is re-read by the **pinned `iceberg` crate** and must come
//!    back byte-identical, so a fixture cannot drift into a shape of our own;
//! 3. every route in the contract is shown to be **answered** by the router we build, so the route
//!    list is a fact about the server and not a description of it.
//!
//! Each of the three has a negative control that turns it red.

mod support;

use iotadb_catalog::conformance::{
    check_route, compare, endpoints, pinned_roundtrip, route_by_id, RouteFixture, CONTRACT,
    ROUTE_NOT_IMPLEMENTED,
};
use serde_json::{json, Value};
use support::{grant_owner_everything, harness, Harness, Reply, WAREHOUSE};

/// The fixtures, in replay order. Each entry is `(id, document)`.
///
/// The order is the scenario's: a fixture that needs a table to exist comes after the fixture that
/// created it. `examples/dump_fixtures.rs` writes them in this same order.
const FIXTURES: &[(&str, &str)] = &[
    ("config.get", include_str!("fixtures/config.get.json")),
    (
        "namespaces.create",
        include_str!("fixtures/namespaces.create.json"),
    ),
    (
        "namespaces.create.copy",
        include_str!("fixtures/namespaces.create.copy.json"),
    ),
    (
        "namespaces.create.empty",
        include_str!("fixtures/namespaces.create.empty.json"),
    ),
    (
        "namespaces.list",
        include_str!("fixtures/namespaces.list.json"),
    ),
    (
        "namespaces.load",
        include_str!("fixtures/namespaces.load.json"),
    ),
    (
        "namespaces.exists",
        include_str!("fixtures/namespaces.exists.json"),
    ),
    (
        "namespaces.update_properties",
        include_str!("fixtures/namespaces.update_properties.json"),
    ),
    ("tables.create", include_str!("fixtures/tables.create.json")),
    ("tables.list", include_str!("fixtures/tables.list.json")),
    ("tables.load", include_str!("fixtures/tables.load.json")),
    ("tables.exists", include_str!("fixtures/tables.exists.json")),
    ("tables.commit", include_str!("fixtures/tables.commit.json")),
    (
        "tables.load.vended",
        include_str!("fixtures/tables.load.vended.json"),
    ),
    (
        "tables.credentials",
        include_str!("fixtures/tables.credentials.json"),
    ),
    (
        "tables.register",
        include_str!("fixtures/tables.register.json"),
    ),
    ("tables.rename", include_str!("fixtures/tables.rename.json")),
    (
        "tables.create.scratch",
        include_str!("fixtures/tables.create.scratch.json"),
    ),
    ("tables.drop", include_str!("fixtures/tables.drop.json")),
    (
        "namespaces.drop",
        include_str!("fixtures/namespaces.drop.json"),
    ),
    (
        "namespaces.list.forbidden",
        include_str!("fixtures/namespaces.list.forbidden.json"),
    ),
    (
        "namespaces.load.not-found",
        include_str!("fixtures/namespaces.load.not-found.json"),
    ),
    (
        "tables.create.conflict",
        include_str!("fixtures/tables.create.conflict.json"),
    ),
    (
        "tables.load.not-found",
        include_str!("fixtures/tables.load.not-found.json"),
    ),
    (
        "namespaces.drop.not-empty",
        include_str!("fixtures/namespaces.drop.not-empty.json"),
    ),
];

/// The same grants the generator primes with.
fn prime_grants(h: &Harness) {
    // The same grant set the generator primes with, including the granted-but-absent `ghost`
    // objects the not-found fixtures need.
    for namespace in ["main", "copy", "empty", "ghost"] {
        grant_owner_everything(h, namespace);
    }
    for table in ["t1", "t1_renamed", "t1_copy", "scratch", "ghost"] {
        h.grant_table("main", table);
        h.grant_table("copy", table);
        h.grant_table("ghost", table);
    }
}

fn method(name: &str) -> servelet_core::Method {
    match name {
        "GET" => servelet_core::Method::GET,
        "POST" => servelet_core::Method::POST,
        "HEAD" => servelet_core::Method::HEAD,
        "DELETE" => servelet_core::Method::DELETE,
        other => panic!("unexpected method {other}"),
    }
}

async fn replay(h: &Harness, fixture: &RouteFixture) -> Reply {
    let headers: Vec<(&str, &str)> = fixture
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let subject = fixture
        .headers
        .get("x-iceberg-principal")
        .map(String::as_str)
        .or(Some(support::OWNER));
    h.call_as(
        subject,
        method(&fixture.method),
        &fixture.path,
        fixture.request.clone(),
        &headers,
    )
    .await
}

#[tokio::test]
async fn every_fixture_is_a_route_the_contract_has() {
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for (id, raw) in FIXTURES {
        let fixture = RouteFixture::parse(raw).unwrap_or_else(|e| panic!("`{id}`: {e}"));
        assert_eq!(&fixture.route, id, "the fixture's own id");
        let route = fixture.contract().unwrap_or_else(|e| panic!("`{id}`: {e}"));
        seen.insert(route.id);
    }
    let missing: Vec<&str> = CONTRACT
        .iter()
        .map(|r| r.id)
        .filter(|id| !seen.contains(id))
        .collect();
    assert!(
        missing.is_empty(),
        "the contract has routes with no fixture pair: {missing:?}"
    );
}

#[tokio::test]
async fn every_fixture_is_reproduced_field_by_field() {
    let h = harness();
    prime_grants(&h);
    let mut total_fields = 0;
    let mut total_pinned = 0;
    for (id, raw) in FIXTURES {
        let fixture = RouteFixture::parse(raw).unwrap_or_else(|e| panic!("`{id}`: {e}"));
        let reply = replay(&h, &fixture).await;
        let body = reply.body.clone().unwrap_or(Value::Null);

        assert_eq!(
            reply.status, fixture.expected.status,
            "`{id}` answered {} — {}",
            reply.status, reply.raw
        );
        let report = compare(id, &body, &fixture.expected)
            .unwrap_or_else(|mismatch| panic!("`{id}` does not conform: {mismatch}"));
        total_fields += report.compared;
        total_pinned += pinned_roundtrip(&body).unwrap_or_else(|e| panic!("`{id}`: {e}"));
    }
    assert!(
        total_fields >= 300,
        "a conformance run that compares {total_fields} fields is not comparing much: the fixtures \
         cover the whole body of every route, so a fall this low means documents stopped being \
         compared"
    );
    assert!(
        total_pinned >= 10,
        "the pinned crate should have re-read at least ten documents, read {total_pinned}"
    );
    println!("{total_fields} fields compared, {total_pinned} pinned documents re-read");
}

#[tokio::test]
async fn the_check_turns_red_when_a_field_is_renamed() {
    // Negative control for the payload check: take the real `tables.list` answer, rename one field,
    // and require the comparison to fail **naming that field**.
    let raw = FIXTURES
        .iter()
        .find(|(id, _)| *id == "tables.list")
        .map(|(_, raw)| *raw)
        .expect("the fixture");
    let fixture = RouteFixture::parse(raw).unwrap();
    let h = harness();
    grant_owner_everything(&h, "main");
    let _ = h.create_namespace("main").await;
    let _ = h.create_table("main", "t1").await;
    let reply = replay(&h, &fixture).await;
    let mut body = reply.body.clone().expect("a body");
    compare("tables.list", &body, &fixture.expected).expect("the unmutated answer conforms");

    let identifiers = body
        .get_mut("identifiers")
        .and_then(Value::as_array_mut)
        .expect("identifiers");
    identifiers[0]["name"] = json!(identifiers[0]["name"].as_str().unwrap().to_uppercase());
    let mismatch = compare("tables.list", &body, &fixture.expected).expect_err("must differ");
    assert_eq!(mismatch.path, "/identifiers/0/name");
    assert_eq!(
        mismatch.kind,
        iotadb_catalog::conformance::MismatchKind::Value
    );
}

#[tokio::test]
async fn the_pinned_crate_rejects_a_document_that_is_not_icebergs() {
    // Negative control for the pinned-document check: the fixture is re-read clean, a hand-edited
    // metadata document is not.
    let raw = FIXTURES
        .iter()
        .find(|(id, _)| *id == "tables.load")
        .map(|(_, raw)| *raw)
        .expect("the fixture");
    let fixture = RouteFixture::parse(raw).unwrap();
    let body = fixture.expected.body.clone().expect("a body");
    assert!(pinned_roundtrip(&body).expect("the fixture's metadata is iceberg's") >= 1);

    let mut broken = body.clone();
    broken["metadata"]["format-version"] = json!("two");
    assert!(
        pinned_roundtrip(&broken).is_err(),
        "`format-version` is an integer in iceberg's document"
    );
}

#[tokio::test]
async fn every_contract_route_is_answered_by_the_router_we_build() {
    let h = harness();
    prime_grants(&h);
    // Build the state the routes expect, so a 404 is about a resource rather than about a route.
    let _ = h.create_namespace("main").await;
    let _ = h.create_table("main", "t1").await;

    let mut checked = 0;
    for route in CONTRACT {
        let path = concrete(route.path);
        let reply = h
            .call_as(
                Some(support::OWNER),
                method(route.method),
                &path,
                Some(json!({})),
                &[],
            )
            .await;
        let body = reply.body.clone().unwrap_or(Value::Null);
        check_route(route, (reply.status, &body)).unwrap_or_else(|mismatch| {
            panic!(
                "route conformance: {} ({})",
                mismatch.reason, mismatch.route
            )
        });
        checked += 1;
    }
    assert_eq!(checked, CONTRACT.len());
    assert_eq!(
        endpoints().len(),
        CONTRACT.len(),
        "the published endpoint list and the contract are the same list"
    );
}

#[tokio::test]
async fn the_route_check_turns_red_for_a_route_that_is_not_there() {
    // Negative control: the mutation is a request to a path no route registered. The router's own
    // fallback must say so, and the check must report it — so "every route answers" is not a
    // statement that could pass for a router with no routes at all.
    let h = harness();
    let reply = h
        .call_as(
            Some(support::OWNER),
            servelet_core::Method::GET,
            &format!("/v1/{WAREHOUSE}/namespaces/main/views"),
            None,
            &[],
        )
        .await;
    let body = reply.body.clone().expect("the fallback answers JSON");
    assert_eq!(
        body["error"]["type"],
        json!(ROUTE_NOT_IMPLEMENTED),
        "{}",
        reply.raw
    );

    // The same body, fed to the check for a route the contract *does* have, is reported.
    let route = route_by_id("tables.list").expect("a contract route");
    let mismatch = check_route(route, (reply.status, &body)).expect_err("must be reported");
    assert_eq!(mismatch.route, "tables.list");
    assert!(mismatch.reason.contains("no route answered"));
}

fn concrete(path: &str) -> String {
    // The contract's paths are relative to the mount (`/config`, `/{prefix}/namespaces`), which is
    // how lakekeeper's endpoint table spells them; the request carries the base.
    format!(
        "/v1{}",
        path.replace("{prefix}", WAREHOUSE)
            .replace("{namespace}", "main")
            .replace("{table}", "t1")
    )
}

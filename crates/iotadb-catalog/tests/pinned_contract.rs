//! The strong conformance gate: our REST envelope against **lakekeeper's own types**.
//!
//! `crate::rest` transcribes the payload documents from lakekeeper's pinned revision rather than
//! importing them, because lakekeeper's `iceberg-ext` only builds with a workspace-wide
//! `RUSTFLAGS="--cfg tracing_unstable"` (see the `pinned-contract` feature's note in `Cargo.toml`).
//! This file removes the transcription as a source of doubt: every fixture body is parsed by
//! `iceberg_ext`'s own struct for that route, re-serialized, and required to be **the same JSON**.
//!
//! Same JSON out means: same field names, same nesting, same optional-field policy (absent rather
//! than null where the pinned revision omits), same types. A field we invented, renamed, dropped,
//! or spelled `null` where the contract omits it fails here.
//!
//! ```sh
//! RUSTFLAGS="--cfg tracing_unstable" \
//!   cargo test -p iotadb-catalog --features pinned-contract --test pinned_contract
//! ```

#![cfg(feature = "pinned-contract")]

use iceberg_ext::catalog::rest as pinned;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::Value;

/// The fixtures, keyed by the contract response document they carry. Same files, same order, as
/// `tests/conformance.rs`.
const BODIES: &[(&str, &str, &str)] = &[
    // (fixture id, pinned type, body)
    (
        "config.get",
        "CatalogConfig",
        include_str!("fixtures/config.get.json"),
    ),
    (
        "namespaces.create",
        "CreateNamespaceResponse",
        include_str!("fixtures/namespaces.create.json"),
    ),
    (
        "namespaces.create.copy",
        "CreateNamespaceResponse",
        include_str!("fixtures/namespaces.create.copy.json"),
    ),
    (
        "namespaces.create.empty",
        "CreateNamespaceResponse",
        include_str!("fixtures/namespaces.create.empty.json"),
    ),
    (
        "namespaces.list",
        "ListNamespacesResponse",
        include_str!("fixtures/namespaces.list.json"),
    ),
    (
        "namespaces.load",
        "GetNamespaceResponse",
        include_str!("fixtures/namespaces.load.json"),
    ),
    (
        "namespaces.exists",
        "-",
        include_str!("fixtures/namespaces.exists.json"),
    ),
    (
        "namespaces.update_properties",
        "UpdateNamespacePropertiesResponse",
        include_str!("fixtures/namespaces.update_properties.json"),
    ),
    (
        "tables.create",
        "LoadTableResult",
        include_str!("fixtures/tables.create.json"),
    ),
    (
        "tables.list",
        "ListTablesResponse",
        include_str!("fixtures/tables.list.json"),
    ),
    (
        "tables.load",
        "LoadTableResult",
        include_str!("fixtures/tables.load.json"),
    ),
    (
        "tables.exists",
        "-",
        include_str!("fixtures/tables.exists.json"),
    ),
    (
        "tables.commit",
        "CommitTableResponse",
        include_str!("fixtures/tables.commit.json"),
    ),
    (
        "tables.load.vended",
        "LoadTableResult",
        include_str!("fixtures/tables.load.vended.json"),
    ),
    (
        "tables.credentials",
        "LoadCredentialsResponse",
        include_str!("fixtures/tables.credentials.json"),
    ),
    (
        "tables.register",
        "LoadTableResult",
        include_str!("fixtures/tables.register.json"),
    ),
    (
        "tables.rename",
        "-",
        include_str!("fixtures/tables.rename.json"),
    ),
    (
        "tables.create.scratch",
        "LoadTableResult",
        include_str!("fixtures/tables.create.scratch.json"),
    ),
    (
        "tables.drop",
        "-",
        include_str!("fixtures/tables.drop.json"),
    ),
    (
        "namespaces.drop",
        "-",
        include_str!("fixtures/namespaces.drop.json"),
    ),
    // refusals: the error envelope
    (
        "namespaces.list.forbidden",
        "Error",
        include_str!("fixtures/namespaces.list.forbidden.json"),
    ),
    (
        "namespaces.load.not-found",
        "Error",
        include_str!("fixtures/namespaces.load.not-found.json"),
    ),
    (
        "tables.create.conflict",
        "Error",
        include_str!("fixtures/tables.create.conflict.json"),
    ),
    (
        "tables.load.not-found",
        "Error",
        include_str!("fixtures/tables.load.not-found.json"),
    ),
    (
        "namespaces.drop.not-empty",
        "Error",
        include_str!("fixtures/namespaces.drop.not-empty.json"),
    ),
];

fn body(raw: &str) -> Value {
    let fixture: Value = serde_json::from_str(raw).expect("a fixture");
    fixture
        .get("response")
        .and_then(|r| r.get("body"))
        .cloned()
        .unwrap_or(Value::Null)
}

/// Parse with the pinned type and require the re-serialization to be the same JSON.
fn round_trip<T>(raw: &str) -> Result<Value, String>
where
    T: DeserializeOwned + Serialize,
{
    let document = body(raw);
    let parsed: T = serde_json::from_value(document.clone())
        .map_err(|e| format!("lakekeeper's type cannot read this body: {e}"))?;
    serde_json::to_value(&parsed).map_err(|e| e.to_string())
}

#[test]
fn every_response_body_is_lakekeepers_own_document() {
    for (id, kind, raw) in BODIES {
        let document = body(raw);
        if *kind == "-" {
            assert_eq!(document, Value::Null, "`{id}` has no body");
            continue;
        }
        let back = match *kind {
            "CatalogConfig" => round_trip::<pinned::CatalogConfig>(raw),
            "CreateNamespaceResponse" => round_trip::<pinned::CreateNamespaceResponse>(raw),
            "ListNamespacesResponse" => round_trip::<pinned::ListNamespacesResponse>(raw),
            "GetNamespaceResponse" => round_trip::<pinned::GetNamespaceResponse>(raw),
            "UpdateNamespacePropertiesResponse" => {
                round_trip::<pinned::UpdateNamespacePropertiesResponse>(raw)
            }
            "ListTablesResponse" => round_trip::<pinned::ListTablesResponse>(raw),
            "LoadTableResult" => round_trip::<pinned::LoadTableResult>(raw),
            "CommitTableResponse" => round_trip::<pinned::CommitTableResponse>(raw),
            "LoadCredentialsResponse" => round_trip::<pinned::LoadCredentialsResponse>(raw),
            "Error" => round_trip::<pinned::IcebergErrorResponse>(raw),
            other => panic!("`{id}` names a pinned type this test does not know: {other}"),
        }
        .unwrap_or_else(|e| panic!("`{id}`: {e}"));
        assert_eq!(
            back, document,
            "`{id}` is not the document lakekeeper's own type produces"
        );
    }
}

#[test]
fn every_request_body_is_lakekeepers_own_document() {
    let requests: &[(&str, &str)] = &[
        (
            "namespaces.create",
            include_str!("fixtures/namespaces.create.json"),
        ),
        (
            "namespaces.update_properties",
            include_str!("fixtures/namespaces.update_properties.json"),
        ),
        ("tables.create", include_str!("fixtures/tables.create.json")),
        ("tables.commit", include_str!("fixtures/tables.commit.json")),
        (
            "tables.register",
            include_str!("fixtures/tables.register.json"),
        ),
        ("tables.rename", include_str!("fixtures/tables.rename.json")),
    ];
    for (id, raw) in requests {
        let fixture: Value = serde_json::from_str(raw).expect("a fixture");
        let request = fixture
            .get("request")
            .cloned()
            .unwrap_or_else(|| panic!("`{id}` has a request body"));
        let back = match *id {
            "namespaces.create" => {
                let parsed: pinned::CreateNamespaceRequest =
                    serde_json::from_value(request.clone()).expect("a CreateNamespaceRequest");
                serde_json::to_value(&parsed).unwrap()
            }
            "namespaces.update_properties" => {
                let parsed: pinned::UpdateNamespacePropertiesRequest =
                    serde_json::from_value(request.clone()).expect("an update request");
                serde_json::to_value(&parsed).unwrap()
            }
            "tables.create" => {
                let parsed: pinned::CreateTableRequest =
                    serde_json::from_value(request.clone()).expect("a CreateTableRequest");
                serde_json::to_value(&parsed).unwrap()
            }
            "tables.commit" => {
                let parsed: pinned::CommitTableRequest =
                    serde_json::from_value(request.clone()).expect("a CommitTableRequest");
                serde_json::to_value(&parsed).unwrap()
            }
            "tables.register" => {
                let parsed: pinned::RegisterTableRequest =
                    serde_json::from_value(request.clone()).expect("a RegisterTableRequest");
                serde_json::to_value(&parsed).unwrap()
            }
            "tables.rename" => {
                let parsed: pinned::RenameTableRequest =
                    serde_json::from_value(request.clone()).expect("a RenameTableRequest");
                serde_json::to_value(&parsed).unwrap()
            }
            other => panic!("unexpected request fixture {other}"),
        };
        // A *request* may omit optional fields: the pinned revision's own type serializes them as
        // `null`, and a client that leaves them out is conformant. So the check is that every field
        // the client **did** send survives the pinned type unchanged — which still catches a
        // renamed, retyped or unreadable field, because a field the pinned type does not know
        // disappears from `back` entirely.
        let back = back.as_object().expect("an object");
        for (key, sent) in request.as_object().expect("an object") {
            let Some(received) = back.get(key) else {
                panic!("`{id}` sends `{key}`, which lakekeeper's type does not carry");
            };
            assert_eq!(
                received, sent,
                "`{id}`: field `{key}` is not what lakekeeper's type reads back"
            );
        }
    }
}

#[test]
fn the_error_envelope_is_lakekeepers_and_carries_no_extra_field() {
    // Negative control: our own `ErrorModel` serializes to the same JSON as the pinned one, and a
    // body with an extra key does **not** survive the pinned type's re-serialization.
    let ours = iotadb_catalog::error::CatalogError::NotAuthorized {
        object: "table:main.t1".to_string(),
        relation: "read".to_string(),
        subject: "user:bob".to_string(),
    }
    .to_response();
    let our_json = serde_json::to_value(&ours).unwrap();
    let theirs: pinned::IcebergErrorResponse = serde_json::from_value(our_json.clone()).unwrap();
    assert_eq!(serde_json::to_value(&theirs).unwrap(), our_json);

    let mut doctored = our_json;
    doctored["error"]["extra"] = serde_json::json!("invented");
    let theirs: pinned::IcebergErrorResponse = serde_json::from_value(doctored.clone()).unwrap();
    assert_ne!(
        serde_json::to_value(&theirs).unwrap(),
        doctored,
        "an invented field must not survive the pinned type"
    );
}

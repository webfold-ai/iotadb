//! Conformance: our routes and our payloads, held against the pinned revision.
//!
//! # What is pinned
//!
//! * **lakekeeper** `d1cffa24c7de33ea757e0bd03329689408236f82` — the route table
//!   (`crates/lakekeeper/src/api/endpoints.rs`'s `generate_endpoints! { enum CatalogV1 }`), the
//!   payload documents (`crates/iceberg-ext/src/catalog/rest/*.rs`), and the error envelope.
//! * **iceberg-rust** (lakekeeper's fork) `42cab5d673f796fd4888fd1fec1fc89dccfbb2db` — the deep
//!   documents: `TableMetadata`, `TableUpdate`, `TableRequirement`, `TableIdent`, `NamespaceIdent`.
//!
//! # What "conformance" means here, concretely
//!
//! Three checks, all mechanical:
//!
//! 1. **Route conformance** — every route in [`CONTRACT`] is answered by the router we build
//!    ([`check_route`]), and a route the router does not have is reported as
//!    `RouteNotImplemented` rather than as a plausible-looking 404. A route list that merely
//!    *describes* the contract cannot pass this; the router has to answer.
//! 2. **Payload conformance** — one request/response fixture pair per route (files under
//!    `tests/fixtures/<route>.json`), compared **field by field** against what the server actually
//!    answered ([`compare`]). Every field of the expected body must be present and equal; a field
//!    the server adds and the fixture does not have is a mismatch too, because an extra field is a
//!    contract change the other direction. The fixture is a complete document, so this is a
//!    comparison of the whole body, not a subset match.
//! 3. **Pinned-document conformance** — the parts of a body that are the pinned `iceberg` crate's
//!    own documents (`metadata`, `requirements`, `updates`, `identifiers`) are parsed by that crate
//!    and re-serialized ([`pinned_roundtrip`]). If our document is not iceberg's document, that
//!    fails; the fixtures cannot drift into "our own shape" without this going red.
//!
//! # The volatile fields, named
//!
//! A fixture may declare a **JSON Pointer** (RFC 6901) as volatile; the comparator then requires the
//! field to be *present* and of the *same JSON type* as the fixture's value, and substitutes it.
//! Three things are volatile, and only three, each because something outside this catalog mints it:
//!
//! * `/metadata/table-uuid` — `Uuid::now_v7()` inside the pinned `TableMetadataBuilder`, whose
//!   field is private, so it cannot be pinned from outside;
//! * `/storage-credentials/0/config/s3.access-key-id` and `…/s3.secret-access-key` — a vended
//!   capability, fresh per request by construction. Everything else about the credential,
//!   including its `prefix`, is compared exactly.
//!
//! Every other field in every fixture — `last-updated-ms`, `location`, `metadata-location`,
//! `metadata-log`, `prefix` — is ours to choose and is compared exactly.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

/// The lakekeeper revision the contract below is transcribed from.
pub const PIN_LAKEKEEPER: &str = "d1cffa24c7de33ea757e0bd03329689408236f82";
/// The iceberg-rust revision lakekeeper pins, and we link.
pub const PIN_ICEBERG: &str = "42cab5d673f796fd4888fd1fec1fc89dccfbb2db";

/// The path templates, spelled exactly as the pinned revision spells them with the `/catalog`
/// base removed (lakekeeper mounts the same table under `/catalog/v1`; we mount it under `/v1`).
pub mod path {
    pub const CONFIG: &str = "/config";
    pub const NAMESPACES: &str = "/{prefix}/namespaces";
    pub const NAMESPACE: &str = "/{prefix}/namespaces/{namespace}";
    pub const NAMESPACE_PROPERTIES: &str = "/{prefix}/namespaces/{namespace}/properties";
    pub const TABLES: &str = "/{prefix}/namespaces/{namespace}/tables";
    pub const TABLE: &str = "/{prefix}/namespaces/{namespace}/tables/{table}";
    pub const TABLE_CREDENTIALS: &str =
        "/{prefix}/namespaces/{namespace}/tables/{table}/credentials";
    pub const REGISTER: &str = "/{prefix}/namespaces/{namespace}/register";
    pub const RENAME_TABLE: &str = "/{prefix}/tables/rename";
}

/// One route of the pinned contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    /// The fixture's name (`tests/fixtures/<id>.json`) and the name a mismatch is reported under.
    pub id: &'static str,
    /// `GET`/`POST`/`HEAD`/`DELETE`.
    pub method: &'static str,
    /// One of [`path`].
    pub path: &'static str,
    /// The request document's type name in the pinned revision, if the route takes a body.
    pub request: Option<&'static str>,
    /// The response status, and the response document's type name (`-` for no body).
    pub response: (u16, &'static str),
}

const fn route(
    id: &'static str,
    method: &'static str,
    path: &'static str,
    request: Option<&'static str>,
    status: u16,
    response: &'static str,
) -> Route {
    Route {
        id,
        method,
        path,
        request,
        response: (status, response),
    }
}

/// The routes this catalog serves — every `CatalogV1` endpoint of the pinned revision that is
/// about warehouses, namespaces and tables, and no others.
///
/// Deliberately absent, and named in the report rather than silently missing: the four **view**
/// routes, `ReportMetrics`, `CommitTransaction`, the two **S3 signer** routes and the four
/// **plan/scan** endpoints (which the pinned revision itself marks unimplemented).
pub const CONTRACT: &[Route] = &[
    route(
        "config.get",
        "GET",
        path::CONFIG,
        None,
        200,
        "CatalogConfig",
    ),
    route(
        "namespaces.list",
        "GET",
        path::NAMESPACES,
        None,
        200,
        "ListNamespacesResponse",
    ),
    route(
        "namespaces.create",
        "POST",
        path::NAMESPACES,
        Some("CreateNamespaceRequest"),
        200,
        "CreateNamespaceResponse",
    ),
    route(
        "namespaces.load",
        "GET",
        path::NAMESPACE,
        None,
        200,
        "GetNamespaceResponse",
    ),
    route("namespaces.exists", "HEAD", path::NAMESPACE, None, 204, "-"),
    route("namespaces.drop", "DELETE", path::NAMESPACE, None, 204, "-"),
    route(
        "namespaces.update_properties",
        "POST",
        path::NAMESPACE_PROPERTIES,
        Some("UpdateNamespacePropertiesRequest"),
        200,
        "UpdateNamespacePropertiesResponse",
    ),
    route(
        "tables.list",
        "GET",
        path::TABLES,
        None,
        200,
        "ListTablesResponse",
    ),
    route(
        "tables.create",
        "POST",
        path::TABLES,
        Some("CreateTableRequest"),
        200,
        "LoadTableResult",
    ),
    route(
        "tables.load",
        "GET",
        path::TABLE,
        None,
        200,
        "LoadTableResult",
    ),
    route("tables.exists", "HEAD", path::TABLE, None, 204, "-"),
    route(
        "tables.commit",
        "POST",
        path::TABLE,
        Some("CommitTableRequest"),
        200,
        "CommitTableResponse",
    ),
    route("tables.drop", "DELETE", path::TABLE, None, 204, "-"),
    route(
        "tables.credentials",
        "GET",
        path::TABLE_CREDENTIALS,
        None,
        200,
        "LoadCredentialsResponse",
    ),
    route(
        "tables.register",
        "POST",
        path::REGISTER,
        Some("RegisterTableRequest"),
        200,
        "LoadTableResult",
    ),
    route(
        "tables.rename",
        "POST",
        path::RENAME_TABLE,
        Some("RenameTableRequest"),
        204,
        "-",
    ),
];

/// The `METHOD /v1/path` list `GET /v1/config` publishes, straight from [`CONTRACT`].
#[must_use]
pub fn endpoints() -> Vec<String> {
    CONTRACT
        .iter()
        .map(|r| format!("{} /v1{}", r.method, r.path))
        .collect()
}

/// The contract entry for an id.
#[must_use]
pub fn route_by_id(id: &str) -> Option<&'static Route> {
    CONTRACT.iter().find(|r| r.id == id)
}

/// A route the router failed to answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteMismatch {
    pub route: &'static str,
    pub method: &'static str,
    pub path: &'static str,
    pub reason: String,
}

/// Check that a route was **answered**: pass the response the real router gave for it.
///
/// "Conformance" here means the route answers. The router's fallback answers with
/// [`ROUTE_NOT_IMPLEMENTED`], so a route nobody registered is named rather than disguised as a 404
/// about a missing resource.
///
/// # Errors
///
/// The router did not have the route.
pub fn check_route(route: &Route, response: (u16, &Value)) -> Result<(), RouteMismatch> {
    let (_status, body) = response;
    let error_type = body
        .get("error")
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if error_type == ROUTE_NOT_IMPLEMENTED {
        return Err(RouteMismatch {
            route: route.id,
            method: route.method,
            path: route.path,
            reason: format!(
                "no route answered {method} {path}",
                method = route.method,
                path = route.path
            ),
        });
    }
    Ok(())
}

/// The error `type` the router's fallback answers with, so a missing route is never mistaken for a
/// route that answered "not found" about a resource.
pub const ROUTE_NOT_IMPLEMENTED: &str = "RouteNotImplemented";

/// One route's request/response fixture pair.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteFixture {
    /// This fixture's own id (its file name, and the name a mismatch is reported under).
    pub route: String,
    /// The contract route in [`CONTRACT`] this pair exercises. Several fixtures may exercise one
    /// route — a success, a refusal, a variant — and every route must have at least one.
    pub contract: String,
    pub method: String,
    /// A concrete path (no placeholders), because this is a request that was actually made.
    pub path: String,
    /// The request body, when the route takes one.
    pub request: Option<Value>,
    /// Extra request headers the pair needs (a principal, a delegation header).
    pub headers: BTreeMap<String, String>,
    /// What the route must answer.
    pub expected: Expected,
}

/// The expected answer: status, whole body, and the JSON paths that may differ.
#[derive(Debug, Clone, PartialEq)]
pub struct Expected {
    pub status: u16,
    pub body: Option<Value>,
    /// JSON paths (dotted object keys, `[i]` for array elements) whose *value* may differ between
    /// runs. Presence and JSON type are still checked.
    pub volatile: Vec<String>,
}

impl RouteFixture {
    /// Parse a fixture document. The shape is documented in `tests/fixtures/README.md`.
    ///
    /// # Errors
    ///
    /// The document is not a fixture.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        let obj = value.as_object().ok_or("a fixture is an object")?;
        let string = |key: &str| -> Result<String, String> {
            obj.get(key)
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .ok_or_else(|| format!("fixture needs a string `{key}`"))
        };
        let response = obj
            .get("response")
            .and_then(Value::as_object)
            .ok_or("fixture needs a `response` object")?;
        let status = response
            .get("status")
            .and_then(Value::as_u64)
            .ok_or("fixture needs `response.status`")?;
        let volatile = response
            .get("volatile")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let headers = obj
            .get("headers")
            .and_then(Value::as_object)
            .map(|map| {
                map.iter()
                    .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                    .collect()
            })
            .unwrap_or_default();
        Ok(Self {
            route: string("route")?,
            contract: obj
                .get("contract")
                .and_then(Value::as_str)
                .unwrap_or_else(|| obj.get("route").and_then(Value::as_str).unwrap_or(""))
                .to_string(),
            method: string("method")?,
            path: string("path")?,
            request: obj.get("request").filter(|v| !v.is_null()).cloned(),
            headers,
            expected: Expected {
                status: u16::try_from(status).map_err(|_| "status out of range")?,
                body: response.get("body").filter(|v| !v.is_null()).cloned(),
                volatile,
            },
        })
    }

    /// The contract route this fixture is for.
    ///
    /// # Errors
    ///
    /// The fixture names a route the contract does not have; the method disagrees with the
    /// contract; or it expects a status that is neither the contract's success status nor a 4xx
    /// refusal (a fixture may record a refusal, but it may not invent a 2xx the contract does not
    /// have).
    pub fn contract(&self) -> Result<&'static Route, String> {
        let route = route_by_id(&self.contract)
            .ok_or_else(|| format!("`{}` is not a route in the contract", self.contract))?;
        if route.method != self.method {
            return Err(format!(
                "fixture `{}` says {}, the contract says {}",
                self.route, self.method, route.method
            ));
        }
        let status = self.expected.status;
        let declared = route.response.0;
        if status != declared && !(400..500).contains(&status) {
            return Err(format!(
                "fixture `{}` expects {status}: not the contract's {declared}, and not a refusal",
                self.route
            ));
        }
        Ok(route)
    }
}

/// What a field-by-field comparison found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// How many JSON paths were compared (including the substituted volatile ones).
    pub compared: usize,
    /// The volatile paths that were checked-and-substituted.
    pub volatile: Vec<String>,
}

/// A field that does not match.
#[derive(Debug, Clone, PartialEq)]
pub struct Mismatch {
    pub route: String,
    /// The JSON path, e.g. `metadata.schemas` or `identifiers[1].name`.
    pub path: String,
    pub kind: MismatchKind,
    pub expected: Value,
    pub actual: Value,
}

/// How a field fails to match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MismatchKind {
    /// The server answered a different status.
    Status,
    /// The fixture has the field, the server's body does not.
    Missing,
    /// The server's body has a field the fixture does not — an addition is a contract change too.
    Unexpected,
    /// Both have it, as different JSON types.
    Type,
    /// Both have it, as different values.
    Value,
}

impl std::fmt::Display for Mismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}] {} at `{}`", self.route, kind(self.kind), self.path)?;
        match self.kind {
            MismatchKind::Status => write!(f, ": expected {}, got {}", self.expected, self.actual),
            MismatchKind::Missing => write!(f, ": expected {}", self.expected),
            MismatchKind::Unexpected => write!(f, ": the server sent {}", self.actual),
            MismatchKind::Type | MismatchKind::Value => {
                write!(f, ": expected {}, got {}", self.expected, self.actual)
            }
        }
    }
}

fn kind(k: MismatchKind) -> &'static str {
    match k {
        MismatchKind::Status => "wrong status",
        MismatchKind::Missing => "missing field",
        MismatchKind::Unexpected => "unexpected field",
        MismatchKind::Type => "wrong type",
        MismatchKind::Value => "wrong value",
    }
}

/// Compare an actual response body against a fixture's expected body, **field by field**.
///
/// # Errors
///
/// The first mismatch, named by its JSON path, with both values.
pub fn compare(route: &str, actual: &Value, expected: &Expected) -> Result<Report, Mismatch> {
    if let Some(expected_body) = &expected.body {
        let mut actual = actual.clone();
        let mut report = Report {
            compared: 0,
            volatile: Vec::new(),
        };
        for path in &expected.volatile {
            substitute_volatile(route, &mut actual, expected_body, path, &mut report)?;
        }
        let mut compared = 0;
        diff(
            route,
            &mut Vec::new(),
            &actual,
            expected_body,
            &mut compared,
        )?;
        report.compared = compared;
        Ok(report)
    } else {
        Ok(Report {
            compared: 0,
            volatile: Vec::new(),
        })
    }
}

/// Replace the value at `pointer` in `actual` with the fixture's, after checking it is there and
/// has the same JSON type. This is the *only* way a field escapes exact comparison.
///
/// `pointer` is an RFC 6901 JSON Pointer (`/storage-credentials/0/config/s3.access-key-id`), which
/// is what makes a key containing a dot expressible at all.
fn substitute_volatile(
    route: &str,
    actual: &mut Value,
    fixture: &Value,
    pointer: &str,
    report: &mut Report,
) -> Result<(), Mismatch> {
    let tokens = parse_pointer(pointer).ok_or_else(|| Mismatch {
        route: route.to_string(),
        path: pointer.to_string(),
        kind: MismatchKind::Value,
        expected: Value::Null,
        actual: Value::Null,
    })?;
    let actual_value = pointer_get_mut(actual, &tokens).ok_or_else(|| Mismatch {
        route: route.to_string(),
        path: pointer.to_string(),
        kind: MismatchKind::Missing,
        expected: fixture.clone(),
        actual: Value::Null,
    })?;
    let fixture_value = pointer_get(fixture, &tokens)
        .cloned()
        .unwrap_or(Value::Null);
    if std::mem::discriminant(&*actual_value) != std::mem::discriminant(&fixture_value) {
        return Err(Mismatch {
            route: route.to_string(),
            path: pointer.to_string(),
            kind: MismatchKind::Type,
            expected: fixture_value,
            actual: actual_value.clone(),
        });
    }
    *actual_value = fixture_value;
    report.volatile.push(pointer.to_string());
    Ok(())
}

fn render_pointer(tokens: &[String]) -> String {
    let mut out = String::new();
    for token in tokens {
        out.push('/');
        out.push_str(&token.replace('~', "~0").replace('/', "~1"));
    }
    out
}

fn diff(
    route: &str,
    tokens: &mut Vec<String>,
    actual: &Value,
    expected: &Value,
    compared: &mut usize,
) -> Result<(), Mismatch> {
    *compared += 1;
    match (expected, actual) {
        (Value::Object(e), Value::Object(a)) => {
            for (key, expected_value) in e {
                tokens.push(key.clone());
                let actual_value = a.get(key);
                let outcome = match actual_value {
                    Some(actual_value) => {
                        diff(route, tokens, actual_value, expected_value, compared)
                    }
                    None => Err(Mismatch {
                        route: route.to_string(),
                        path: render_pointer(tokens),
                        kind: MismatchKind::Missing,
                        expected: expected_value.clone(),
                        actual: Value::Null,
                    }),
                };
                tokens.pop();
                outcome?;
            }
            for (key, actual_value) in a {
                if !e.contains_key(key) {
                    tokens.push(key.clone());
                    let path = render_pointer(tokens);
                    tokens.pop();
                    return Err(Mismatch {
                        route: route.to_string(),
                        path,
                        kind: MismatchKind::Unexpected,
                        expected: Value::Null,
                        actual: actual_value.clone(),
                    });
                }
            }
            Ok(())
        }
        (Value::Array(e), Value::Array(a)) => {
            if e.len() != a.len() {
                return Err(Mismatch {
                    route: route.to_string(),
                    path: render_pointer(tokens),
                    kind: MismatchKind::Value,
                    expected: Value::from(e.len()),
                    actual: Value::from(a.len()),
                });
            }
            for (i, (expected_value, actual_value)) in e.iter().zip(a).enumerate() {
                tokens.push(i.to_string());
                let outcome = diff(route, tokens, actual_value, expected_value, compared);
                tokens.pop();
                outcome?;
            }
            Ok(())
        }
        (e, a) => {
            let path = render_pointer(tokens);
            if std::mem::discriminant(e) != std::mem::discriminant(a) {
                return Err(Mismatch {
                    route: route.to_string(),
                    path,
                    kind: MismatchKind::Type,
                    expected: e.clone(),
                    actual: a.clone(),
                });
            }
            if e != a {
                return Err(Mismatch {
                    route: route.to_string(),
                    path,
                    kind: MismatchKind::Value,
                    expected: e.clone(),
                    actual: a.clone(),
                });
            }
            Ok(())
        }
    }
}

/// Split an RFC 6901 JSON Pointer into its reference tokens (`~1` is `/`, `~0` is `~`).
fn parse_pointer(pointer: &str) -> Option<Vec<String>> {
    if pointer.is_empty() {
        return Some(Vec::new());
    }
    let rest = pointer.strip_prefix('/')?;
    Some(
        rest.split('/')
            .map(|token| token.replace("~1", "/").replace("~0", "~"))
            .collect(),
    )
}

fn pointer_get<'a>(value: &'a Value, tokens: &[String]) -> Option<&'a Value> {
    let mut cur = value;
    for token in tokens {
        cur = match cur {
            Value::Array(items) => items.get(token.parse::<usize>().ok()?)?,
            Value::Object(map) => map.get(token)?,
            _ => return None,
        };
    }
    Some(cur)
}

fn pointer_get_mut<'a>(value: &'a mut Value, tokens: &[String]) -> Option<&'a mut Value> {
    let mut cur = value;
    for token in tokens {
        cur = match cur {
            Value::Array(items) => items.get_mut(token.parse::<usize>().ok()?)?,
            Value::Object(map) => map.get_mut(token)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// Parse the parts of a body that are the pinned `iceberg` crate's own documents with that crate,
/// re-serialize them, and require the result to be the same JSON.
///
/// Returns how many pinned documents were checked, so a body that checks none fails loudly in the
/// test rather than passing quietly.
///
/// # Errors
///
/// A document the pinned crate cannot read, or one that reads back differently.
pub fn pinned_roundtrip(body: &Value) -> Result<usize, String> {
    let mut checked = 0;
    let object: Option<&Map<String, Value>> = body.as_object();

    if let Some(metadata) = body.get("metadata") {
        let parsed: iceberg::spec::TableMetadata = serde_json::from_value(metadata.clone())
            .map_err(|e| format!("`metadata` is not iceberg's TableMetadata: {e}"))?;
        let back = serde_json::to_value(&parsed).map_err(|e| e.to_string())?;
        if &back != metadata {
            return Err("`metadata` does not round-trip through TableMetadata".to_string());
        }
        checked += 1;
    }
    if let Some(requirements) = body.get("requirements") {
        let parsed: Vec<iceberg::TableRequirement> =
            serde_json::from_value(requirements.clone())
                .map_err(|e| format!("`requirements` are not iceberg's TableRequirement: {e}"))?;
        let back = serde_json::to_value(&parsed).map_err(|e| e.to_string())?;
        if &back != requirements {
            return Err("`requirements` do not round-trip through TableRequirement".to_string());
        }
        checked += 1;
    }
    if let Some(updates) = body.get("updates") {
        let parsed: Vec<iceberg::TableUpdate> = serde_json::from_value(updates.clone())
            .map_err(|e| format!("`updates` are not iceberg's TableUpdate: {e}"))?;
        let back = serde_json::to_value(&parsed).map_err(|e| e.to_string())?;
        if &back != updates {
            return Err("`updates` do not round-trip through TableUpdate".to_string());
        }
        checked += 1;
    }
    if let Some(identifiers) = body.get("identifiers") {
        let parsed: Vec<iceberg::TableIdent> = serde_json::from_value(identifiers.clone())
            .map_err(|e| format!("`identifiers` are not iceberg's TableIdent: {e}"))?;
        let back = serde_json::to_value(&parsed).map_err(|e| e.to_string())?;
        if &back != identifiers {
            return Err("`identifiers` do not round-trip through TableIdent".to_string());
        }
        checked += 1;
    }
    if let Some(namespaces) = body.get("namespaces") {
        let parsed: Vec<iceberg::NamespaceIdent> = serde_json::from_value(namespaces.clone())
            .map_err(|e| format!("`namespaces` are not iceberg's NamespaceIdent: {e}"))?;
        let back = serde_json::to_value(&parsed).map_err(|e| e.to_string())?;
        if &back != namespaces {
            return Err("`namespaces` do not round-trip through NamespaceIdent".to_string());
        }
        checked += 1;
    }
    if let Some(namespace) = object.and_then(|o| o.get("namespace")) {
        let parsed: iceberg::NamespaceIdent = serde_json::from_value(namespace.clone())
            .map_err(|e| format!("`namespace` is not iceberg's NamespaceIdent: {e}"))?;
        let back = serde_json::to_value(&parsed).map_err(|e| e.to_string())?;
        if &back != namespace {
            return Err("`namespace` does not round-trip through NamespaceIdent".to_string());
        }
        checked += 1;
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn expected(body: Value) -> Expected {
        Expected {
            status: 200,
            body: Some(body),
            volatile: Vec::new(),
        }
    }

    #[test]
    fn identical_documents_compare_clean_and_count_every_path() {
        let report = compare(
            "r",
            &json!({"a": 1, "b": {"c": [1, 2]}}),
            &expected(json!({"a": 1, "b": {"c": [1, 2]}})),
        )
        .unwrap();
        assert_eq!(
            report.compared, 6,
            "the root, `a`, `b`, `b.c`, and both elements of `b.c`"
        );
    }

    #[test]
    fn the_check_has_teeth_a_renamed_field_is_a_mismatch_naming_its_path() {
        // Negative control for the comparator itself: the mutation that turns it red.
        let mismatch = compare(
            "namespaces.list",
            &json!({"next_page_token": null, "namespaces": [["main"]]}),
            &expected(json!({"next-page-token": null, "namespaces": [["main"]]})),
        )
        .unwrap_err();
        assert_eq!(mismatch.kind, MismatchKind::Missing);
        assert_eq!(mismatch.path, "/next-page-token");
    }

    #[test]
    fn an_extra_field_is_a_mismatch_too() {
        let mismatch =
            compare("r", &json!({"a": 1, "b": 2}), &expected(json!({"a": 1}))).unwrap_err();
        assert_eq!(mismatch.kind, MismatchKind::Unexpected);
        assert_eq!(mismatch.path, "/b");
    }

    #[test]
    fn a_wrong_type_is_reported_as_a_type_error_not_a_value_error() {
        let mismatch = compare("r", &json!({"a": "1"}), &expected(json!({"a": 1}))).unwrap_err();
        assert_eq!(mismatch.kind, MismatchKind::Type);
    }

    #[test]
    fn a_volatile_pointer_can_name_a_key_that_contains_a_dot() {
        let mut e = expected(json!({
            "storage-credentials": [{ "config": { "s3.secret-access-key": "<secret>" } }]
        }));
        e.volatile = vec!["/storage-credentials/0/config/s3.secret-access-key".to_string()];
        let report = compare(
            "r",
            &json!({ "storage-credentials": [{ "config": { "s3.secret-access-key": "deadbeef" } }] }),
            &e,
        )
        .unwrap();
        assert_eq!(report.volatile.len(), 1);
    }

    #[test]
    fn a_volatile_field_must_be_present_and_is_then_substituted() {
        let mut e =
            expected(json!({"metadata": {"table-uuid": "00000000-0000-0000-0000-000000000000"}}));
        e.volatile = vec!["/metadata/table-uuid".to_string()];
        let report = compare("r", &json!({"metadata": {"table-uuid": "abc"}}), &e).unwrap();
        assert_eq!(report.volatile, vec!["/metadata/table-uuid".to_string()]);

        // Negative control: with the field declared volatile it is still *required*.
        let mismatch = compare("r", &json!({"metadata": {}}), &e).unwrap_err();
        assert_eq!(mismatch.kind, MismatchKind::Missing);
        assert_eq!(mismatch.path, "/metadata/table-uuid");

        // ...and a declared-but-absent field in a body that has no such document is caught.
        let mismatch = compare("r", &json!({}), &e).unwrap_err();
        assert_eq!(mismatch.path, "/metadata/table-uuid");
    }

    #[test]
    fn every_contract_route_has_a_unique_id_and_a_known_method() {
        let mut ids: Vec<&str> = CONTRACT.iter().map(|r| r.id).collect();
        ids.sort_unstable();
        let before = ids.len();
        ids.dedup();
        assert_eq!(before, ids.len(), "route ids must be unique");
        for route in CONTRACT {
            assert!(
                matches!(route.method, "GET" | "POST" | "HEAD" | "DELETE"),
                "{} has an unexpected method",
                route.id
            );
            assert!(route.path.starts_with('/'));
            assert_eq!(route_by_id(route.id).map(|r| r.id), Some(route.id));
        }
    }

    #[test]
    fn the_published_endpoints_are_the_contract_and_nothing_else() {
        let endpoints = endpoints();
        assert_eq!(endpoints.len(), CONTRACT.len());
        assert!(endpoints.contains(&"GET /v1/config".to_string()));
        assert!(endpoints.contains(&"POST /v1/{prefix}/namespaces/{namespace}/tables".to_string()));
    }

    #[test]
    fn a_fixture_that_names_a_route_outside_the_contract_is_refused() {
        let raw = r#"{"route":"views.list","contract":"views.list","method":"GET","path":"/v1/wh/namespaces/main/views","response":{"status":200,"body":{}}}"#;
        let fixture = RouteFixture::parse(raw).unwrap();
        assert!(fixture.contract().is_err(), "views are not in our contract");
    }

    #[test]
    fn a_fixture_may_record_a_refusal_but_not_an_invented_success() {
        let refused = r#"{"route":"namespaces.load.not-found","contract":"namespaces.load","method":"GET","path":"/v1/wh/namespaces/ghost","response":{"status":404,"body":{"error":{}}}}"#;
        assert!(RouteFixture::parse(refused).unwrap().contract().is_ok());
        let invented = r#"{"route":"namespaces.load.invented","contract":"namespaces.load","method":"GET","path":"/v1/wh/namespaces/ghost","response":{"status":201,"body":{}}}"#;
        assert!(RouteFixture::parse(invented).unwrap().contract().is_err());
    }
}

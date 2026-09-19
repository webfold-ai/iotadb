# iter-9 — `MemoryBackend` trait + `CxdbBackend` adapter

## Status

`superseded` — moved here from syndesi's `docs/specs/` (it was never implemented
there). What actually got built for conversational memory is `src/room.rs`
(`RoomStore`/`Drawer`/content-addressed BLAKE3 storage, hierarchical
wing/room permission, scoped search with `DrawerStats` pruning) — a
different design (no cxdb, no `MemoryBackend` trait) that predates this
document being reconciled against reality. Kept for historical record of
the design that was considered and not pursued; do not implement this as
written without first checking whether `room::core`/`room::ops` already
covers the need.

Original status: `accepted`

## Summary

Reframe `gateway-memory` to two distinct concerns: an *audit-log* path
(today's `EncryptedLog`) and a *conversation-history* path that adapts
to [`strongdm/cxdb`](https://github.com/strongdm/cxdb). Introduce a
`MemoryBackend` trait so consumers (twn-cortex, future agentic
workflows) can pick a backend without code changes. Ship a
`CxdbBackend` adapter behind a `cxdb` cargo feature that talks to a
running cxdb server.

The trait surface lives in a new crate `gateway-memory-backend`. The
adapter ships in the same crate behind a feature gate; cxdb itself is
NOT vendored.

## Out of scope

- Writing a cxdb client from scratch. The adapter MUST use cxdb's
  existing HTTP API at `:9010/v1/contexts/...`.
- Vendoring cxdb. The adapter targets a running cxdb server.
- Migration tooling from `EncryptedLog` to cxdb. Distinct concerns; no
  data flows between them.
- Encryption-at-rest for cxdb. cxdb has no encryption story; classify
  the backend as `Restricted` if PII flows through it and gate writes
  via `gateway-classify`.

## Public surface

```rust
// crates/gateway-memory-backend/src/lib.rs

pub use gateway_ast_index::Classification;
pub use gateway_classify::Principal;

pub enum MemoryError {
    NotFound(String),
    Unauthorized,
    Backend(String),
    Serialization(serde_json::Error),
    Io(std::io::Error),
}

/// Reference to a stored record. `id` is backend-specific; for cxdb it
/// is the `turn_id` returned on append.
pub struct RecordId(pub String);

pub struct Record {
    pub id: RecordId,
    pub parent: Option<RecordId>,
    pub kind: String,         // e.g. "user-message", "assistant-message", "tool-call"
    pub created_at_ms: u64,
    pub classification: Classification,
    pub payload: serde_json::Value,
}

/// Filter for `read_branch` / `query`. All fields are AND-combined.
pub struct Filter {
    pub kind: Option<String>,
    pub since_ms: Option<u64>,
    pub until_ms: Option<u64>,
    pub max_records: Option<usize>,
}

#[async_trait::async_trait]
pub trait MemoryBackend: Send + Sync {
    /// Append a new record under `parent`. If `parent` is `None`, the
    /// record starts a new context. Returns the new record's id.
    async fn append(
        &self,
        principal: &Principal,
        parent: Option<&RecordId>,
        record: Record,
    ) -> Result<RecordId, MemoryError>;

    /// Read a single record by id. Returns `Unauthorized` if the
    /// principal cannot Fetch the record's classification.
    async fn read(
        &self,
        principal: &Principal,
        id: &RecordId,
    ) -> Result<Record, MemoryError>;

    /// Read the chain of records from a leaf back to the root.
    /// Records denied by classification are silently filtered.
    async fn read_branch(
        &self,
        principal: &Principal,
        leaf: &RecordId,
        filter: &Filter,
    ) -> Result<Vec<Record>, MemoryError>;

    /// Backend identifier for provenance. e.g. `"cxdb-v1"`, `"in-memory"`.
    fn backend_id(&self) -> &str;
}

/// In-memory test backend. Provided always; useful for tests.
pub struct InMemoryBackend { /* … */ }
impl InMemoryBackend {
    pub fn new(classifier: Box<dyn gateway_classify::Classifier>) -> Self;
}

/// cxdb HTTP-API adapter. Behind feature `cxdb`.
#[cfg(feature = "cxdb")]
pub struct CxdbBackend { /* … */ }

#[cfg(feature = "cxdb")]
impl CxdbBackend {
    /// `base_url` is the cxdb HTTP endpoint, e.g. `http://localhost:9010`.
    pub fn new(
        base_url: impl Into<String>,
        classifier: Box<dyn gateway_classify::Classifier>,
    ) -> Self;

    /// Override the HTTP client (e.g. for custom timeouts / TLS roots).
    pub fn with_client(self, client: reqwest::Client) -> Self;
}
```

## Behavior

1. The crate `gateway-memory-backend` MUST live at
   `crates/gateway-memory-backend/`.
2. The trait `MemoryBackend` MUST be `async_trait`-decorated and
   `Send + Sync`.
3. Every `MemoryBackend::append` MUST call
   `Classifier::is_authorised(principal, Action::Modify, record.classification)`
   before persisting. Denied appends MUST return
   `MemoryError::Unauthorized`, not silent-drop.
4. Every `MemoryBackend::read` MUST call `Classifier::is_authorised(...,
   Action::Fetch, ...)` before returning. Denied reads MUST return
   `MemoryError::Unauthorized`.
5. `MemoryBackend::read_branch` MUST silently filter denied records
   (consistent with the `Classifier` trait contract from iter-4) but
   MUST emit a `tracing::debug!` event per denial.
6. `InMemoryBackend` MUST be available unconditionally (not feature-gated).
7. `CxdbBackend` MUST live behind a `cxdb` cargo feature.
8. `CxdbBackend` MUST translate to cxdb's HTTP API:
   - `append` → `POST /v1/contexts/{ctx_id}/append` with payload
     `{ type_id: "twn.gateway.Record", type_version: 1, data: <payload> }`.
   - `read` → `GET /v1/contexts/{ctx_id}/turns/{turn_id}`.
   - `read_branch` → walk parent links via successive `GET` calls;
     cxdb does not expose a single-call branch read in v1.
9. `CxdbBackend::backend_id` MUST return `"cxdb-v1"`.
10. `CxdbBackend::append` MUST persist the `classification` value as a
    cxdb record attribute (so the operator can query unclassified
    records out-of-band).
11. The crate MUST compile under both `--no-default-features` and
    `--features cxdb`. CI MUST verify both.
12. Workspace deny lints (`unwrap_used`, `panic`, `print_*`) apply.
    Library code MUST NOT use `.unwrap()`.

### `gateway-memory` reframing

The implementing PR MUST update the `gateway-memory` crate's `lib.rs`
top-level doc-comment + `crates/gateway-memory/Cargo.toml`
description to clarify scope:

> "Encrypted append-only audit log. Storage primitive for security
> events and immutable records. For conversation history, see
> `gateway-memory-backend` + `CxdbBackend`."

The implementing PR MUST NOT delete or modify `EncryptedLog` itself.

## Test plan

- **MUST** `InMemoryBackend` round-trip: append → read returns the same
  payload.
- **MUST** `InMemoryBackend` denies append for principals without the
  modify role.
- **MUST** `InMemoryBackend` denies read for principals below the
  classification threshold.
- **MUST** `InMemoryBackend::read_branch` filters denied records and
  preserves order from leaf to root.
- **MUST** `Filter` `kind` / `since_ms` / `until_ms` / `max_records`
  each independently constrain the result set.
- **MUST** Anonymous principal denied for every `Internal+` record.
- **SHOULD** `CxdbBackend` HTTP request shape matches cxdb v1 spec
  (test via mock reqwest server, e.g. `wiremock-rs`).
- **SHOULD** `CxdbBackend` translates HTTP 4xx to `MemoryError::Backend`
  with the response body included.
- **MAY** Property test for branch chain length: appending N records
  yields a `read_branch` of length N.

Total ≥ 8 tests.

## CI gate

The implementing PR MUST pass:

```bash
cargo check  -p gateway-memory-backend
cargo check  -p gateway-memory-backend --features cxdb
cargo test   -p gateway-memory-backend
cargo test   -p gateway-memory-backend --features cxdb
cargo clippy -p gateway-memory-backend --all-targets -- -D warnings
cargo clippy -p gateway-memory-backend --features cxdb --all-targets -- -D warnings
cargo fmt    -p gateway-memory-backend --check
```

The PR MUST add `gateway-memory-backend` to the platform-crate lanes in
`.github/workflows/ci.yml` (four lanes) and to the `feature-matrix`
job (with `--features cxdb`).

## Deferred

- **iter-9b**: `OpenTelemetry` span propagation through the
  `MemoryBackend` calls.
- **iter-9c**: Bulk-append API for high-throughput agent loops.
- **iter-9d**: Adapters for `mempalace-rs` / `Supermemory` if/when a
  consumer asks.

# Conformance fixtures

One **request/response pair per route**, and the reason the REST surface is verifiable rather than
described. Each file is a document this shape:

```json
{
  "route": "tables.load",                  // this fixture's own id (its file name)
  "contract": "tables.load",               // the route in CONTRACT (src/conformance.rs) it exercises
  "method": "GET",
  "path": "/v1/wh/namespaces/main/tables/t1",
  "headers": { "x-iceberg-principal": "user:bob" },   // optional; a request header the pair needs
  "request": { },                          // optional; the request body, verbatim
  "response": {
    "status": 200,
    "body": { },                           // the response body, verbatim
    "volatile": ["/metadata/table-uuid"]   // optional; JSON Pointers compared for presence+type only
  }
}
```

## How they are made, and why that is not circular

`cargo run -p iotadb-catalog --example dump_fixtures` replays one scenario against a live catalog on
a pinned clock and writes what the server actually answered. So a fixture is a **real answer**, not
a hand-written guess.

It becomes evidence in `tests/conformance.rs`, three ways:

1. every fixture is replayed against a **fresh** server and compared to the fixture **field by
   field** — a missing field, an extra field, a wrong type and a wrong value are four different
   failures, each naming its JSON Pointer;
2. every deep document in every body (`metadata`, `requirements`, `updates`, `identifiers`,
   `namespaces`) is re-read by the **pinned `iceberg` crate** and must come back identical, so a
   fixture cannot drift into a shape of our own;
3. with the `pinned-contract` feature, every body is also parsed by **lakekeeper's own
   `iceberg_ext` type** for that route and must re-serialize to the same JSON — see
   `tests/pinned_contract.rs`.

## Volatile fields

Three, and only three, each because something outside this crate mints it:

| Pointer | Why |
|---|---|
| `/metadata/table-uuid` | `Uuid::now_v7()` inside the pinned `TableMetadataBuilder`; the field is private, so it cannot be pinned from outside |
| `/storage-credentials/0/config/s3.access-key-id` | a vended capability, fresh per request |
| `/storage-credentials/0/config/s3.secret-access-key` | the same capability's secret |

Everything else — `last-updated-ms`, `location`, `metadata-location`, `metadata-log`, the credential
`prefix` — is ours to choose and is compared exactly. A volatile field is still **required**: the
comparator checks it is present and has the fixture's JSON type before substituting it.

## Editing them

Do not hand-edit. Change the scenario in `examples/dump_fixtures.rs` and regenerate:

```sh
cargo run -p iotadb-catalog --example dump_fixtures
cargo test -p iotadb-catalog --test conformance
```

If a body changes shape without the scenario changing, the conformance test fails and says which
route and which pointer.

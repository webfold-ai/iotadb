# sangdb

Sangdb — the canonical sangorm/data store engine, extracted from bedrock. Webfold primitives underneath.

## What it is

sangdb is part of the Webfold substrate — a Rust-native stack extracted from
the Webfold fold monorepo and now published as a stand-alone crate.

## One repo, one workspace

This repository is the single home of the engine, its wire/server modules, the journal and the application binary
(owner decision 2026-10-06). Each file exists once.

| Member | What |
|---|---|
| `.` (`sangdb`) | the engine (five faces) plus `http`, `http_stack`, `s3`, `meili`, `crud`, `masq`, `geo_embed`, `resp`, `resp_durable` and `posting_durable` (formerly the separate `sangdb-core` repo) |
| `sangdb-log/` | CRC-framed, fsync'd append-only log; the RESP journal is built on it |
| `sangdb-server/` | the application binary (HTTP + RESP2 + Postgres wire); refuses to start without `SANGDB_DATA_DIR` (`SANGDB_EPHEMERAL=1` opts in to RAM-only) |
| `auth/kleis/` | the credential plane (root `kleis` crate; its `provider/` sub-workspace is not imported yet) |

RAM-only state is named so at every call site: `resp::new_ephemeral_state()`, `resp::new_ephemeral_row_table()` and
`posting_durable::PostingStore::ephemeral()`. Use `resp::open_durable(dir)` and `PostingStore::open(dir)` for anything
that must survive a restart.

**Durable faces now:** the RESP row face (strings, lists, sorted sets, hashes) and the posting face (documents + BM25).
**Still RAM-only:** the column/fold, vector, stream, S3, Meilisearch (`/meili`), rel-graph and SQL faces (see `sangdb-server/README.md`).

## Build

```sh
cargo build --release
```

## Surfaces

| Surface | Where |
|---|---|
| Crate root | `src/lib.rs` |
| Binary (if any) | `src/bin/<bin>` |
| Ontology (the one implementation) | `src/ontology/` (`sangdb::ontology`) |
| Ontology reflect/union CLI | `src/bin/ontology_reflect.rs` |

## Integration

Pin via Cargo:

```toml
[dependencies]
sangdb = { path = "../sangdb" }
```

Webfold substrate: crates.io: `sangdb`

## Ontology: one canonical implementation

`sangdb::ontology` is the only implementation of the ontology layer (schema/entity/provenance,
Foundry-style object/link/action types, `Relationships`, `OntologyStore`, OWL/Turtle and
OpenAPI/GraphQL/SQL importers, conflict resolution, reasoning, the reflective face, domain
catalogues). Other repos depend on it (`sangdb = { git = "https://github.com/webfold-ai/sangdb" }`)
and must not carry their own copy. The former copies were consolidated here:

| Former copy | Disposition |
|---|---|
| `Webfold/ontology-store` | source removed; it was this module minus `relationships.rs` |
| `Webfold/biota` `app/src/ontology/` | source removed; only unique piece (`ontology_reflect` CLI) now lives in `src/bin/` |
| `Webfold/domain-ontologies` | keeps its catalogue data, imports `sangdb::ontology`; its `darkweb` catalogue is the one catalogue not in this crate |
| `Webfold/ontology-forecast` | the modelfold-dependent forecaster, depends on `sangdb::ontology` |
| `Webfold/sangdb-core` | still vendors six ontology data types (`ontology_types.rs`) to avoid this crate's dependency cone; not consolidated |

## License

SPDX: `Apache-2.0`. Webfold substrate (fold-extracted).

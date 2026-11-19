# iotadb

Iotadb — the data store engine. Row, column, posting, vector and edge faces
over version-chunked durable storage. Webfold AI primitives underneath.

## What it is

iotadb is part of the Webfold AI substrate — a Rust-native stack extracted from
the fold monorepo and now published as a stand-alone crate.

## One repo, one workspace

This repository is the single home of the engine, its wire/server modules, the journal and the application binary
(owner decision 2026-10-06). Each file exists once.

| Member | What |
|---|---|
| `.` (`iotadb`) | the engine (five faces) plus `http`, `http_stack`, `s3`, `meili`, `crud`, `masq`, `geo_embed`, `resp`, `resp_durable` and `posting_durable` (formerly the separate `iotadb-core` repo) |
| `iotadb-log/` | CRC-framed, fsync'd append-only log; the RESP journal is built on it |
| `iotadb-server/` | the application binary (HTTP + RESP2 + Postgres wire); refuses to start without `IOTADB_DATA_DIR` (`IOTADB_EPHEMERAL=1` opts in to RAM-only) |
| `auth/kleis/` | the credential plane (root `kleis` crate; its `provider/` sub-workspace is not imported yet) |

RAM-only state is named so at every call site: `resp::new_ephemeral_state()`, `resp::new_ephemeral_row_table()` and
`posting_durable::PostingStore::ephemeral()`. Use `resp::open_durable(dir)` and `PostingStore::open(dir)` for anything
that must survive a restart.

**Durable faces now:** the RESP row face (strings, lists, sorted sets, hashes) and the posting face (documents + BM25).
**Still RAM-only:** the column/fold, vector, stream, S3, Meilisearch (`/meili`), rel-graph and SQL faces (see `iotadb-server/README.md`).

## Build

```sh
cargo build --release
```

## Surfaces

| Surface | Where |
|---|---|
| Crate root | `src/lib.rs` |
| Binary (if any) | `src/bin/<bin>` |
| Ontology (the one implementation) | `src/ontology/` (`iotadb::ontology`) |
| Ontology reflect/union CLI | `src/bin/ontology_reflect.rs` |

## Integration

Pin via Cargo:

```toml
[dependencies]
iotadb = { path = "../iotadb" }
```

Webfold AI substrate: crates.io: `iotadb`

## Ontology: one canonical implementation

`iotadb::ontology` is the only implementation of the ontology layer (schema/entity/provenance,
Foundry-style object/link/action types, `Relationships`, `OntologyStore`, OWL/Turtle and
OpenAPI/GraphQL/SQL importers, conflict resolution, reasoning, the reflective face, domain
catalogues). Other repos depend on it (`iotadb = { git = "https://github.com/webfold-ai/iotadb" }`)
and must not carry their own copy. The former copies were consolidated here:

| Former copy | Disposition |
|---|---|
| `Webfold AI/ontology-store` | source removed; it was this module minus `relationships.rs` |
| `Webfold AI/biota` `app/src/ontology/` | source removed; only unique piece (`ontology_reflect` CLI) now lives in `src/bin/` |
| `Webfold AI/domain-ontologies` | keeps its catalogue data, imports `iotadb::ontology`; its `darkweb` catalogue is the one catalogue not in this crate |
| `Webfold AI/ontology-forecast` | the modelfold-dependent forecaster, depends on `iotadb::ontology` |
| `webfold-ai/iotadb-core` | still vendors six ontology data types (`ontology_types.rs`) to avoid this crate's dependency cone; not consolidated |

## License

SPDX: `Apache-2.0`. Webfold AI substrate (fold-extracted).

<!-- webfold-release:start -->
## What this is

**iotadb** is the durable store underneath the stack: the RESP row face, the append-only event log, and the durable posting/BM25 face the search and crawl indexes live in.

## Quick start

```bash
cargo build --release -p iotadb-server
IOTADB_DATA_DIR=/var/lib/iotadb ./target/release/iotadb-server 8081 6379 5433
```

## Status

Merged on `main`: the durable posting face (PR #24) and the event log (PR #25); the lockfile fix for `--locked` builds is PR #29.

## Reproducing the published numbers

The MLCommons atlas, the fleet benchmark, and the pre-print's tables are reproduced by the
`webfold-ai/peregrine` package (private during the release window): one setup script, one test runner,
and a setup guide that names the dataset, the hardware tiers, and the expected values per tier.
Numbers quoted here are measured outputs of merged `main` commits, not projections.

## Authors and attribution

- **Lucas 'Paperboy' Rose-Winters** — creator of the durable-state lineage this store extends; his work inspired and underpins it.
- **Clay Townsend** and **Liam Lloyd** — core of the pre-print and of the benchmark narrative.
- **Webfold AI** (Launceston, Tasmania, Australia) — platform integration, production services,
  release engineering, and the business framing.

## License

See `LICENSE` in this repository. Third-party datasets and models keep their own terms; the
reproduction guide names each one and where its licence applies.

## Part of

**Webfold AI** — an Australian AI lab based in Tasmania, Australia. <https://webfold.ai>
## Where the rest of the stack lives

This repository is one part of the Webfold stack. The parts you need are **not** here:

| what | where |
|---|---|
| **the evals** — one binary, 101 benchmarks, closed-form scoring, zero model calls in the judging path | [`webfold-ai/agent-evals`](https://github.com/webfold-ai/agent-evals) |
| **the gates** — the caretakers that refuse work (policy, provenance, scope) | [`webfold-ai/caretaker`](https://github.com/webfold-ai/caretaker) |
| **the store** — the substrate; new storage code belongs here | [`webfold-ai/iotadb`](https://github.com/webfold-ai/iotadb) |
| **the training** — the distributed fleet and the Gram/RidgeFold shards | [`webfold-ai/webtrainer`](https://github.com/webfold-ai/webtrainer) |
| **the models** — the model crates and the checkpoint format | [`webfold-ai/modelfold`](https://github.com/webfold-ai/modelfold), [`webfold-ai/seed-format`](https://github.com/webfold-ai/seed-format) |
| **the serving** — the engine, the gateway and the admission guard | [`webfold-ai/peregrine-ng`](https://github.com/webfold-ai/peregrine-ng), [`webfold-ai/ai-gateway`](https://github.com/webfold-ai/ai-gateway), [`webfold-ai/guardfold`](https://github.com/webfold-ai/guardfold) |
| **the statistics** — the monoid, the Gram, the significance tests | [`webfold-ai/statfold`](https://github.com/webfold-ai/statfold) |
| **the product** — the engine | [`webfold-ai/webfold`](https://github.com/webfold-ai/webfold) |
| **the agent** — the coding agent the harness adapters are written for | [`webfold-ai/webfold-coding-agent`](https://github.com/webfold-ai/webfold-coding-agent) |

**The evals are the gate.** A change is measured by `agent-evals` (or by the benchmark
harness in this repository), never by a private script:

```sh
git clone https://github.com/webfold-ai/agent-evals && cd agent-evals
cargo build --release
./target/release/agent_evals list                    # every benchmark it knows
./target/release/agent_evals run <bench> --dataset=<file>.jsonl
```

If a benchmark you need does not exist there, add it there — not in a scratch
directory next to the code.

<!-- webfold-release:end -->

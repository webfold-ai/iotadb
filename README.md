# iotadb

![iotadb](assets/social-card.png)

A data store written in Rust. One engine keeps rows, columns, documents with full-text search, vectors and relationship graphs on top of versioned, durable storage. A server binary speaks the Redis, Postgres and HTTP protocols.

## Status

Research preview (see Cargo.toml for the current version; not published on crates.io). Licence: Apache-2.0 (`LICENSE`, `NOTICE`).

- In the server build, the Redis-protocol row store, the document/BM25 search store, the event log and the relationship (`/rel/*`) store are durable. The column/fold, vector, stream (queue), Meilisearch-style and SQL faces are held in memory there. `/s3` is durable when `IOTADB_LAKE_DIR` is set (every write is sealed before it is acknowledged; SIGKILL restart test green on the build box, 2026-11-30) and RAM-only otherwise. The code for them exists and is tested in-process. The plan to move every face onto the one chunk store is `docs/design/faces-on-chunks.md`.
- General faces require a Kleis API key with scope `iotadb:access`; the dataset HTTP surface also accepts exact repository-scoped keys. The listeners bind
  `127.0.0.1` by default. TLS is configurable with `IOTADB_TLS_CERT` and `IOTADB_TLS_KEY` (see `SECURITY.md`).
- A gate run recorded in `docs/NIX.md` (2026-10-23) lists `fmt`, `clippy`, `doc`, `deny` and `audit` failing, and the default `cargo test` failing on one stale example import. Check that file before trusting a green build.

## What it does

iotadb stores data in several shapes in one process. The engine calls each shape a face:

- **Row**: key to value, served over the Redis protocol (RESP2).
- **Column**: group-by queries that update incrementally.
- **Posting**: documents with BM25 text search.
- **Vector**: approximate nearest-neighbour search using locality-sensitive hashing.
- **Edge**: relationships between things, with reachability and permission checks.

Underneath, data is split into content-addressed chunks and organised into versions, so you can branch, merge and read an old version. An append-only event log with one global revision number is also included. Other workspace members are `iotadb-log` (a CRC-checked, fsync'd append-only log), `iotadb-server` (the daemon), `auth/kleis` (API keys and secrets), `bm25`, `crates/iotadb-catalog` and `codeindex`. Episodic memory for agents is a module inside the engine crate (`crate::memory`).

The older, longer description of the engine, with its internal wording, is kept in [`docs/DESIGN-NOTES.md`](docs/DESIGN-NOTES.md). Some multiplier figures quoted there come from a crate header and were not re-measured. Treat them as indicative, not as measured results.

## Storage, datasets and agent memory

**Lorelake** is the versioned content-addressed lake inside iotaDB, not a
separate database. It includes a self-hosted private Hub-compatible API for datasets and models: create repositories, commit ordinary and large files, pin immutable revisions,
download with the stock Hugging Face Python client, and automatically sync Funes
agent trajectories from Lance. Native LFS streaming, Parquet import, exact
repository credentials and verified indexed session retrieval use the same
durable storage. Telos and Nexus can publish explicitly reviewed memory snapshots to private Hub datasets using the same client and immutable commit contracts.

[Private model registry and memory publication](docs/MODEL-REGISTRY.md) ·
[Technical article: private model checkpoints and memory](docs/articles/private-model-registry-and-memory.md) ·
[Quickstart: private Hub and Funes](docs/DATASETS.md#quickstart-private-hub-and-funes) ·
[Technical article: private, versioned agent memory](docs/articles/funes-private-dataset-hub.md) ·
[Measured CPU, RSS, PSS and I/O](docs/benchmarks/funes-segments-native-20261231.json).

Choose the face that matches the access pattern:

| Need | Interface | Persistence |
| --- | --- | --- |
| Small mutable state, queues of keys | RESP2 row face | Durable row journal |
| Search text and documents | HTTP posting/BM25 | Durable posting log |
| Corpus datasets, files, snapshots | `/s3/*` and Lorelake Rust API | Durable with `IOTADB_LAKE_DIR` |
| Search sharded corpora | `/lake/:collection/search` (LXS3) | Loaded lake snapshot; bounded peer search available |
| Agent trajectory datasets | Funes ATIF and Lance manifest CDC, bounded immutable JSONL segments; Hub dataset create, commit, basic LFS, info and resolution; Parquet import | Same durable Lorelake refs |
| Model and adapter checkpoints | Hub model registry, scoped keys, commits, basic LFS, exact revision downloads | Separate model refs, same durable storage |
| Reviewed agent memory | Telos memory/ATIF or Nexus managed corpus snapshots via stock Hub client | Private dedicated dataset with source digest and parent CAS |
| Large streaming blobs and OCI layers | Optional native [blob face](docs/BLOB.md) | Content-addressed chunks and durable refs |
| Authorization relationships | `/rel/*` | Durable rel store |
| Analytics, vectors, SQL and stream faces | HTTP / Postgres wire | RAM-only in the server build |

Start with [the dataset and Funes guide](docs/DATASETS.md) for private
Hugging Face dataset reads/writes, native basic LFS streaming, automatic local Funes Lance CDC and Parquet publication. The Hub-shaped
face is deliberately limited: it is not a replacement for the complete Hub
service, training runtime, Git server or native Xet CAS. Dataset- and model-scoped Kleis read/write credentials are supported for the bounded Hub surface; general operator credentials remain tenant-wide.

## Quick start

A local trial: no authentication, loopback only. The opt-out value is exact; any other value is a startup error.

```sh
cargo build --release -p iotadb-server
IOTADB_DATA_DIR=./data IOTADB_BIND=127.0.0.1 IOTADB_ALLOW_UNAUTHENTICATED=i-understand-every-face-is-open \
  ./target/release/iotadb-server 8080 6379 5432
curl -s http://127.0.0.1:8080/readyz     # -> ready
```

With a key (the server must be stopped when a key is minted; the command prints the key id, never the key):

```sh
./target/release/iotadb-mint-key ./kleis demo local ./key
IOTADB_DATA_DIR=./data IOTADB_KLEIS_DIR=./kleis IOTADB_AUTH_TENANT=demo ./target/release/iotadb-server 8080 6379 5432 &
curl -s -H "Authorization: Bearer $(cat ./key)" http://127.0.0.1:8080/readyz     # -> ready
```

| Argument | Default | Wire | Face | Backing code |
|---|---|---|---|---|
| 1st | 8080 | HTTP | column/fold, vector (RAM) and posting (durable) | `iotadb::http` |
| 2nd | 6379 | RESP2 | row face (`redis-cli`/`ioredis` compatible) | `iotadb::resp::serve` |
| 3rd | 5432 | Postgres wire | SQL face | `iotadb::resp::pg_serve` |

Plus, on the HTTP port: `/rel/write`, `/rel/check`, `/rel/delete` (authzed-shaped
rel-graph, `iotadb::rel_store::DurableRel`).

| Environment variable | Meaning |
|---|---|
| `IOTADB_DATA_DIR` | **required** unless `IOTADB_EPHEMERAL=1`; the durable root (row journal, posting log, event log, chunks) |
| `IOTADB_EPHEMERAL=1` | RAM-only run; the demo corpus exists only here and is never mixed into a real data directory |
| `IOTADB_KLEIS_DIR`, `IOTADB_AUTH_TENANT` | **required** unless `IOTADB_ALLOW_UNAUTHENTICATED` is given: the Kleis store and tenant whose broad or dataset-scoped keys guard the applicable faces |
| `IOTADB_BIND` | bind address, an IP literal; defaults to `127.0.0.1`. A non-loopback address also needs `IOTADB_ALLOW_NON_LOOPBACK_BIND=<that address>` |
| `IOTADB_ALLOW_UNAUTHENTICATED` | `i-understand-every-face-is-open` runs every face with no authentication (loopback only; logged and in the banner). See `SECURITY.md` |

**Durable today:** the RESP row face, the posting face (documents + BM25), the event log, the rel-graph (`/rel/*`) and `/s3` (with `IOTADB_LAKE_DIR`).
**RAM-only in this build:** column/fold, vector, stream (queue), Meilisearch (`/meili`) and SQL faces (see `docs/design/faces-on-chunks.md`).

---

## The credential plane (`auth/kleis/`)

API keys and secrets as one engine over the `.kvlog` append-only file: a keyed-record face, a relation (policy) face
and a rate-limit/lease fold. `iotadb-server` uses it to authenticate every face; `SECURITY.md` has the listener
defaults, the two opt-outs and the minting command.

## Use as a library


```toml
[dependencies]
iotadb = { git = "https://github.com/webfold-ai/iotadb" }
```

## Scope and non-goals

- It is not a drop-in replacement for Postgres, Redis, Meilisearch or Qdrant. It speaks parts of their protocols.
- TLS is optional; configure certificates and transport policy before a remote deployment.
- Bounded peer lake search federation is available; this is not consensus replication or a general distributed SQL cluster.
- It makes no performance claim in this README. Benchmarks live in `bench/`, a separate Cargo workspace; each result needs its own receipt.
  That workspace pins a private research dependency and is not needed for the default build.

## Publishing

Crates from this repository go to the organization's private registry, never crates.io:
`iotadb`, `iotadb-bm25`, `kleis` and `iotadb-log` declare `publish = ["freighter"]`, where
`freighter` is the registry name a developer or CI Cargo config defines (the registry's address
and credential are not repository content). The release targets are in
`.caretaker/release-targets.toml`; releases are planned and applied by caretaker at the release
tag, not by a hand `cargo publish`. The other workspace members (`iotadb-server`,
`iotadb-codeindex`, `iotadb-cluster`, `iotadb-catalog`, `iotadb-sim`) declare `publish = false`.

## Licence

Apache-2.0. See [`LICENSE`](LICENSE), [`NOTICE`](NOTICE), [`ATTRIBUTION.md`](ATTRIBUTION.md) and
[`THIRD-PARTY-LICENSES.md`](THIRD-PARTY-LICENSES.md) (generated from `Cargo.lock` by `scripts/third-party-licenses.py`).

## Attribution

Lucas Rose-Winters created the durable-state lineage that this store extends. Clay Townsend and Liam Lloyd are the core of the pre-print and the benchmark work. Webfold AI (Launceston, Tasmania) does platform integration and release engineering. Third-party datasets and models keep their own licences.

## Security contact

Report vulnerabilities privately through GitHub's "Report a vulnerability" form on this repository. See [`SECURITY.md`](SECURITY.md). Do not open a public issue.

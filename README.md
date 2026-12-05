# iotadb

![iotadb](assets/social-card.png)

A data store written in Rust. One engine keeps rows, columns, documents with full-text search, vectors and relationship graphs on top of versioned, durable storage. A server binary speaks the Redis, Postgres and HTTP protocols.

## Status

Research preview, version 0.1.0 (not published on crates.io; it is a git dependency). The repository is private.

- In the server build, the Redis-protocol row store, the document/BM25 search store, the event log and the relationship (`/rel/*`) store are durable. The column/fold, vector, stream (queue), Meilisearch-style and SQL faces are held in memory there. `/s3` is durable when `IOTADB_LAKE_DIR` is set (every write is sealed before it is acknowledged; SIGKILL restart test green on the build box, 2026-11-30) and RAM-only otherwise. The code for them exists and is tested in-process. The plan to move every face onto the one chunk store is `docs/design/faces-on-chunks.md`.
- The server does not authenticate its HTTP, Redis or Postgres ports. Run it on a trusted network, or set `IOTADB_BIND=127.0.0.1`.
- A gate run recorded in `docs/NIX.md` (2026-10-23) lists `fmt`, `clippy`, `doc`, `deny` and `audit` failing, and the default `cargo test` failing on one stale example import. Check that file before trusting a green build.
- This change did not build or run anything (not verified).

## What it does

iotadb stores data in several shapes in one process. The engine calls each shape a face:

- **Row**: key to value, served over the Redis protocol (RESP2).
- **Column**: group-by queries that update incrementally.
- **Posting**: documents with BM25 text search.
- **Vector**: approximate nearest-neighbour search using locality-sensitive hashing.
- **Edge**: relationships between things, with reachability and permission checks.

Underneath, data is split into content-addressed chunks and organised into versions, so you can branch, merge and read an old version. An append-only event log with one global revision number is also included. Other workspace members are `iotadb-log` (a CRC-checked, fsync'd append-only log), `iotadb-server` (the daemon), `auth/kleis` (API keys and secrets), `bm25`, `crates/iotadb-catalog` and `codeindex`. Episodic memory for agents is a module inside the engine crate (`crate::memory`).

The older, longer description of the engine, with its internal wording, is kept in [`docs/DESIGN-NOTES.md`](docs/DESIGN-NOTES.md). Some multiplier figures quoted there come from a crate header and were not re-measured. Treat them as unverified.

## Quick start

From `iotadb-server/src/main.rs` and `SECURITY.md`. Not verified.

```sh
cargo build --release -p iotadb-server
IOTADB_DATA_DIR=./data IOTADB_BIND=127.0.0.1 ./target/release/iotadb-server 8080 6379 5432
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
| `IOTADB_KLEIS_DIR`, `IOTADB_AUTH_TENANT` | **required** unless `IOTADB_ALLOW_UNAUTHENTICATED` is given: the kleis store and tenant whose keys (scope `iotadb:access`) every face checks |
| `IOTADB_BIND` | bind address, an IP literal; defaults to `127.0.0.1`. A non-loopback address also needs `IOTADB_ALLOW_NON_LOOPBACK_BIND=<that address>` |
| `IOTADB_ALLOW_UNAUTHENTICATED` | `i-understand-every-face-is-open` runs every face with no authentication (loopback only; logged and in the banner). See `SECURITY.md` |

**Durable today:** the RESP row face, the posting face (documents + BM25), the event log, the rel-graph (`/rel/*`) and `/s3` (with `IOTADB_LAKE_DIR`).
**RAM-only in this build:** column/fold, vector, stream (queue), Meilisearch (`/meili`) and SQL faces (see `docs/design/faces-on-chunks.md`).

---

## 6 · The credential plane (`auth/kleis/`)

To use the engine as a library:

```toml
[dependencies]
iotadb = { git = "https://github.com/webfold-ai/iotadb" }
```

## Scope and non-goals

- It is not a drop-in replacement for Postgres, Redis, Meilisearch or Qdrant. It speaks parts of their protocols.
- It does not provide authentication on its network ports.
- It does not provide clustering in the server.
- It makes no performance claim in this README. Benchmarks live in `bench/`, a separate Cargo workspace; each result needs its own receipt.

## Licence

Apache-2.0. See [`LICENSE`](LICENSE).

## Attribution

Lucas Rose-Winters created the durable-state lineage that this store extends. Clay Townsend and Liam Lloyd are the core of the pre-print and the benchmark work. Webfold AI (Launceston, Tasmania) does platform integration and release engineering. Third-party datasets and models keep their own licences.

## Security contact

Report vulnerabilities privately through GitHub's "Report a vulnerability" form on this repository. See [`SECURITY.md`](SECURITY.md). Do not open a public issue.

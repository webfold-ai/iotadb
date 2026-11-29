# iotadb

A data store written in Rust. One engine keeps rows, columns, documents with full-text search, vectors and relationship graphs on top of versioned, durable storage. A server binary speaks the Redis, Postgres and HTTP protocols.

## Status

Research preview, version 0.1.0 (not published on crates.io; it is a git dependency). The repository is private.

- In the server build, only the Redis-protocol row store and the document/BM25 search store are durable. The column, vector, event-stream, S3, Meilisearch-style, relationship and SQL faces are held in memory there. The code for them exists and is tested in-process.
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

The three arguments are the HTTP, Redis and Postgres ports (defaults 8080, 6379, 5432). `IOTADB_DATA_DIR` is required unless you set `IOTADB_EPHEMERAL=1` for a RAM-only run.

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

# iotadb

**The data store engine of the Webfold substrate.** Five faces — row, column, posting,
vector, edge — over version-chunked durable storage, with `Lorelake` as the runtime
that versions, indexes, transfers and reads them.

This repository is the **single home** of the engine, its wire surfaces, the journal,
the credential plane and the episodic-memory module. Each file exists once.

- Crate: `iotadb` 0.1.0 · SPDX `Apache-2.0`.
- Workspace members at `0a773cb` (`Cargo.toml` `[workspace] members`): `.` (engine),
  `iotadb-log`, `iotadb-server`, `auth/kleis`, `bm25` (crate `iotadb-bm25`), `cluster`,
  `crates/iotadb-catalog`, `codeindex`, `sim`. Episodic memory is a module of the engine
  crate (`src/memory/`), not a workspace member.
- The engine crate header (`src/lib.rs`) describes the model: the 18-lifted data plane as
  **five faces of one `wirefold::Table`**, all `.seed`. The engine also carries a
  *stream/event-log* face (`src/event_log.rs`, `src/gossip.rs`). This README documents what
  the code actually does.

> `bench/` is a separate Cargo workspace (it is not a member of the root workspace); see
> `bench/README.md`.

---

## 1 · The collapse: five faces, not eighteen engines

The engine's own header (`src/lib.rs:11-25`) states the model and quotes the measured
comparison it is based on ("`iota adapt web` reads the 17 store/scan/search systems as
ONE kind (~1.07 b/sym) and spicedb as the one off-axis 2nd kind"):

| face | applicative | the `/` | systems subsumed | status quoted in the header |
|---|---|---|---|---|
| **row** | Seed | `key → canonical value` | rocksdb · sqlite · postgres · valkey · clickhouse · iceberg · vortex · garage · rustfs | proven |
| **column** | foldKey | `GROUP BY`, incremental + exact | clickhouse · datafusion · spark · polars · hadoop | "51–517× vs DuckDB" |
| **posting** | membership | `WHERE` / `LIKE` / BM25 scan | meilisearch · opensearch · elasticsearch | "4× vs regex" |
| **vector** | resonance | multi-table LSH (ANN) | qdrant | proven (`CosineRecall`/`LSHRecall`) |
| **edge** | predicate | reachability / ACL | spicedb | proven |

Those multiplier figures are **quoted from the crate header**, not re-measured here.

The header also records the proof lineage: each face is a Lean primitive in the Song
corpus (`Table`/`Web`/`Tabular`, `proof/Runtime/Iotadb`). The Rust crate is rung three.

**Beyond the five**, the engine carries surfaces that span them rather than replace
them: the **event log / stream face** (`src/event_log.rs` — append-only, gap-free,
idempotent, one global revision, durable across restart; `src/gossip.rs` for networked
transport), and the **durability/runtime layer** (`Lorelake`, `src/durable_fs.rs`).

---

## 2 · Repository map

| Path | What lives there |
|---|---|
| `src/lib.rs` | the engine: faces, `Lorelake`, chunk store, version graph, five-face API |
| `src/http.rs` | HTTP face — column/fold, posting, vector, stream |
| `src/http_stack.rs` | the HTTP + ring-hash surface this crate builds on |
| `src/resp.rs`, `src/resp_durable.rs` | RESP2 row-face server and its write-ahead journal |
| `src/sqlexec.rs` | write side of the SQL face (INSERT/UPDATE/DELETE/CREATE/ALTER/DROP) |
| `src/posting_durable.rs`, `src/lex_bm25.rs` | the ONE posting face: the durable document store (`PostingStore`, journaled through `iotadb-log`) and the one ranking (`Bm25Index`/`Bm25Searcher` over `LXS3` `LexBm25Segment`); the formula is the shared `iotadb-bm25` crate |
| `src/meili.rs` | the Meilisearch wire vocabulary over that face (`Bm25Index` + `LexBm25Segment`): a wire adapter, no index of its own |
| `src/vector.rs`, `src/lsh.rs` | the vector face: `LshIndex` (the one ANN index, `src/lsh.rs`) served through `VectorCollection` and the quantised `QuantIndex` (`src/vector.rs`) |
| `src/mrl.rs` | Matryoshka prefix truncation over the same `QuantIndex` (a coarse prefix column, not a second vector store) |
| `src/ontology/` | the one ontology implementation + domain catalogues |
| `src/event_log.rs`, `src/events_http.rs` | event log face and its HTTP surface |
| `src/gossip.rs`, `src/shuffle.rs` | gossip transport, distributed order-free `GROUP BY` |
| `src/partition.rs`, `src/durable_fs.rs` | content-defined column partitioning; whole-file snapshot seam |
| `src/s3.rs`, `src/s3_loop.rs` | S3-compatible object face; manifest-driven immutable-segment loop |
| `src/mqtt.rs`, `src/otlp.rs`, `src/prisma.rs`, `src/experiment.rs`, `src/jev.rs` | MQTT v3.1.1 client, OTLP→iotadb bridge, Prisma/Neon/Upstash landing, ML-ops experiment store, decision layer |
| `src/review.rs`, `src/bom.rs`, `src/trace_sink.rs`, `src/workflow.rs` | review pipeline, AI bill-of-materials, T19 trace-ontology persistence, workflow store |
| `src/codebook.rs`, `src/geo_embed.rs`, `src/raw_sync.rs`, `src/sqlite.rs`, `src/masq.rs`, `src/client.rs` | Lloyd codebook, GeoJSON embeddings, Lorelake raw-sync client, read-only SQLite reader, shims, client |
| `src/bin/ontology_reflect.rs` | ontology reflect/union CLI |
| `iotadb-log/` | CRC32-framed, fsync-policy append-only log (std-only, Aeneas-extractable) |
| `iotadb-server/` | the daemon: HTTP + RESP2 + Postgres wire (+ `/rel/*`) |
| `auth/kleis/` | the credential plane (API keys + OpenBao/Vault secrets, one shape) |
| `src/memory/` | fold-native episodic memory retrieval, a module of the engine crate (the former `memoryfold/` directory is gone); the benchmark binaries are `src/bin/*` (87 files at `0a773cb`) |
| `bm25/` | `iotadb-bm25` — the one BM25 scoring formula and nothing else (owner rule 2026-11-16: BM25 has one home); it stores no postings and builds no index |
| `docs/` | `NIX.md` (gate results), `REVIEW-RUNBOOK.md`, `REVIEW-SCHEMA.md` |
| `bench-results/` | measured artifacts: `lanes_bench.json`, `mrl_bench_norenorm.json`, `mrl_bench_renorm.json` |
| `tests/` | store durability, cross-process, big-record, snapshot, trace-sink, review-pipeline tests |
| `proof/`, `bench/` | the Lean/Aeneas/benchmark harness subtree |

---

## 3 · The five faces, one by one

### 3.1 Row face — Seed (`key → canonical value`)

- **Code:** `src/resp.rs` (a real RESP2 TCP server, raw sockets — "not HTTP"), `src/resp_durable.rs` (the write-ahead journal that makes it survive a restart), `src/sqlexec.rs`.
- **Wire:** RESP2 on `:6379` (`redis-cli`/`ioredis` compatible); **Postgres wire** on `:5432` (`resp::pg_serve`: StartupMessage handling, simple query protocol, socket-tested in `resp::tests`). Stated scope, per the crate's own comments: `SELECT <agg>(<col>|*) FROM <table> [WHERE ...] [GROUP BY ...]`.
- **Durability:** `resp::open_durable(dir)` (durable) vs `resp::new_ephemeral_state()` / `resp::new_ephemeral_row_table()` (RAM-only, named at every call site).
- **Types:** strings, lists, sorted sets, hashes.

### 3.2 Column face — foldKey (`GROUP BY`, incremental + exact)

- **Code:** the original and most complete face — `Table<String, i64>` folds served over HTTP (`src/http.rs`), `src/crud.rs` (list/CRUD routes generated by `iotadb_crud_for_collection!`), `src/sqlexec.rs` (write side), `src/partition.rs` (content-defined partitioning + per-partition min/max so a predicate scan skips whole partitions), `src/durable_fs.rs` (the filesystem seam under every whole-file snapshot writer).
- **Wire convention** (from `src/http.rs`): `GET /` lists table names + row counts; `GET /<table>` streams rows as NDJSON (`application/x-ndjson`); `POST /<table>/ingest` folds more rows in — the fold surface is live, not a snapshot.
- **Durability:** RAM-only in the current server build (see §5).

### 3.3 Posting face — membership (`WHERE` / `LIKE` / BM25)

- **Code:** one implementation, not three. `src/posting_durable.rs` is the durable document store (upsert/delete/drop by id, journaled through `iotadb-log` when the server has a data directory, **BM25 at `/<table>/bm25`**); its ranking is `src/lex_bm25.rs`, the one posting index (`LexBm25Segment`/`Bm25Index`/`Bm25Searcher` over `LXS3`, multi-segment union); the formula is the shared `iotadb-bm25` crate. `src/meili.rs` is the Meilisearch route vocabulary over the same `Bm25Index`/`LexBm25Segment` (its own module doc records that it rebuilds the index per query): a wire adapter with no index of its own.
- **Wire:** `POST /<table>/posting/ingest` with NDJSON `{id,text,payload}` per document (the shape `webfold-saas-api`'s `PostingClient::ingest` sends), plus `/:table/search` and `/:table/search_prefix` membership routes.
- **Durability:** **durable** — the posting face survives a restart by replaying `posting.log` from the data directory. `PostingStore::ephemeral()` is the RAM-only variant.
- **Where crawls land:** the Webfold API's crawl path ingests here (BM25 documents, inline text + payload). Content-addressed chunk writes (`put_chunk`) exist but are **not** what that path uses — see §7.

### 3.4 Vector face — resonance (multi-table LSH ANN)

- **Code:** one vector index. `src/lsh.rs` is `LshIndex`, the ANN index built on the LSH primitives `modelfold::arch::speclane` proved (`http.rs` caches one per table in `VectorTable::index` and reuses it until the next write); `src/vector.rs` is the SangData three faces over one store that serve it (`VectorCollection`, the quantised `QuantIndex`, `rrf` fusion). `src/mrl.rs` is Matryoshka prefix truncation over the same `QuantIndex`; `src/geo_embed.rs` turns GeoJSON features into MRL-ordered embeddings. `src/jev.rs` is the decision layer over the memory pipeline, and `src/codebook.rs` is the δS=0 Lloyd codebook fit (`Song Boost.lean`) that checkpoint compression (`compress_tensor`) calls — not the vector index's quantiser, which is `vector.rs::Codebook`.
- **Wire:** HTTP; **durability:** RAM-only in the current server build.

### 3.5 Edge face — predicate (reachability / ACL)

- **Code:** `src/ontology/` — the one ontology implementation: schema/entity/provenance, Foundry-style object/link/action types, `Relationships`, `OntologyStore`, OWL/Turtle and OpenAPI/GraphQL/SQL importers, conflict resolution, reasoning, the reflective face, domain catalogues (`agent_sessions`, `board`, `civic`, `codebase_memory`, `conflicts`, `dbx`, `foundry`, `geopolity`, …).
- **Wire:** `iotadb::rel_store::DurableRel` (the in-memory `RelGraph` was deleted in Orca item 183) — authzed/Zanzibar-shaped relationship tuples — exposed by the daemon over HTTP (first wired here): `POST /rel/write`, `POST /rel/check` → `{"allowed":true}`, `POST /rel/delete`. `check` is a FIFO-worklist port of `Iotadb.lean:351-357`'s transitive userset-rewrite walk.
- **Durability:** RAM-only in the current server build; the edge face is otherwise in-process.

### 3.6 Event log / stream face — the shared log

`src/event_log.rs`: an append-only, gap-free, idempotent log of events with a global revision, durable across a restart, described in its own header as "the single shared log under the Webfold agent platform". `src/gossip.rs` carries it over native gossip (no iroh dependency); `src/shuffle.rs` turns `GossipLog` broadcast + `fold_group` into a **distributed `GROUP BY` with no coordinator**. `src/http.rs` exposes the stream face as `Log`/`ConsumerGroup` (job-queue/Kafka-Iggy-shaped push/poll, proven in `proof/StreamGroups.lean`: `group_isolated` + `poison_is_friction`, no broker).

---

## 4 · Lorelake — the runtime over the store

`Lorelake` (`src/lib.rs:3561`) is the versioned, chunked, indexable runtime the other
faces sit on. It is **not** a separate store: it is the runtime view over the same
engine state, with `chunks: ChunkStore` (`src/lib.rs:3142-3150`).

### 4.1 Versions, refs, merges

| API | Line | What it does |
|---|---|---|
| `commit` / `commit_onto` | 3675 / 3682 | write a new version of a ref (`commit_onto` takes explicit parents) |
| `commit_indexed` / `commit_indexed_onto` | 3694 / 3702 | commit **with indexes** (`IndexInput` segment bytes, zero extra objects) |
| `append_indexed` | 3747 | append to a ref with indexes |
| `commit_with` / `commit_if_changed` | 4020 / 4035 | commit with a `Note`; or only if content changed |
| `resolve_ref` / `list_refs` / `delete_ref` | 4144 / 4151 / 4158 | ref management |
| `log` / `log_from` | 4065 / 4074 | ref history / history from a version |
| `checkout` / `diff` | 4100 / 4115 | read a version's data; diff two versions |
| `is_ancestor` / `merge_base` / `merge` / `merge_from` | 3848 / 3948 / 3992 / 3610 | ancestry and three-way merge |
| `absorb` / `fork_ref` | 3864 / 3930 | absorb another lake; fork a new ref from a version |
| `artifact` / `read_segment` | 3778 / 3802 | read a version's artifact bytes; read one segment |
| `time_segments` / `read_time_range` | 3818 / 3834 | time-indexed segment selection and range reads |
| `annotate` / `note` | 4050 / 4055 | attach/read a note on a version |
| `register_version` / `receive` / `get_version` | 4196 / 4213 / 4240 | version bookkeeping and peer receipt |
| `get_inventory` / `peer_fetch` | 4298 / 4321 | peer inventory and chunk fetch |
| `chunk_count` | 4139 | how many chunks the lake holds |

### 4.2 Chunks: content-addressed bytes, point-get reads

| API | Line | What it does |
|---|---|---|
| `put_chunk(data) -> String` | 4177 | stores bytes, returns `to_hex(&blake3(data))` — **content-addressed** |
| `get_chunk_bytes` / `has_chunk` | 4248 / 4254 | read/lookup by hash |
| `read_chunk_into(hash, &mut buf)` | 4268 | read into a caller buffer (no copy of the whole store); the sibling implementation at **3238** **re-verifies the blake3 of what it read** (**3250**) |
| `iter_hashes` / `missing_chunks` | 4273 / 4282 | enumerate; compute what a peer is missing |
| `mark_backed` | 4261 | record that a chunk is durable on disk |

Chunk **backends**: `MemoryChunkBackend` (5741) and `S3ChunkBackend` (5775).

### 4.3 Indexed commits

`IndexInput` (3341) carries an index segment's bytes plus its zone: `IndexInput::lex`
for a lexical segment, `IndexInput::time` for a time-partitioned one (each with
`PartitionStats { min, max, rows }`). `commit_indexed` / `append_indexed` attach those
segments to a version **without new objects** — the segment bytes cost zero extra
objects, and `absorb`/`fork_ref`/`seal_to_dir` stay untouched.

`src/trace_sink.rs` uses exactly this path: it persists `crate::memory::trace_ontology::TraceNode`
into a `Lorelake` via `commit_indexed_onto`, as one artifact.

### 4.4 Durability and transfer

- `src/durable_fs.rs` — the filesystem seam under every whole-file snapshot writer.
- `src/raw_sync.rs` — the Lorelake **raw batch protocol** client primitives (promoted out of `examples/lorelake_sync.rs` so a real caller can use them).
- Peer transfer: `receive` / `get_inventory` / `peer_fetch` / `missing_chunks`.

---

## 5 · The daemon (`iotadb-server/`)

A standalone, Dockerized daemon ported from the monolith's own binary onto the engine
crate in this workspace.

```sh
cargo build --release -p iotadb-server
IOTADB_DATA_DIR=/var/lib/iotadb ./target/release/iotadb-server 8080 6379 5432
```

| Argument | Default | Wire | Face | Backing code |
|---|---|---|---|---|
| 1st | 8080 | HTTP | column/fold, vector (RAM) and posting (durable) | `iotadb::http` |
| 2nd | 6379 | RESP2 | row face (`redis-cli`/`ioredis` compatible) | `iotadb::resp::serve` |
| 3rd | 5432 | Postgres wire | SQL face | `iotadb::resp::pg_serve` |

Plus, on the HTTP port: `/rel/write`, `/rel/check`, `/rel/delete` (authzed-shaped
rel-graph, `iotadb::rel_store::DurableRel`; the in-memory `RelGraph` was deleted in
Orca item 183).

| Environment variable | Meaning |
|---|---|
| `IOTADB_DATA_DIR` | **required** unless `IOTADB_EPHEMERAL=1`; the durable root (row journal, posting log, event log, chunks) |
| `IOTADB_EPHEMERAL=1` | RAM-only run; the demo corpus exists only here and is never mixed into a real data directory |
| `IOTADB_BIND` | bind address; defaults to `0.0.0.0`, and the server forces `127.0.0.1` when an unauthenticated store would otherwise be network-reachable (`iotadb-server/src/main.rs:126-133`) |

**Durable today:** the RESP row face and the posting face (documents + BM25).
**RAM-only in this build:** column/fold, vector, stream, S3, Meilisearch (`/meili`),
rel-graph and SQL faces (per `README.md` and `iotadb-server/README.md`).

---

## 6 · The credential plane (`auth/kleis/`)

`kleis` — "the credential plane on iotadb". Unkey (API keys) and OpenBao/Vault
(secrets) are **the same shape**: a keyed record plus a relation. The API consumes it
for sealed secrets, TOTP (`webfold totp`, `webfold secret-put`) and MCP
`webfold_totp`; the `provider/` sub-workspace is **not** imported yet.

## 7 · Memory and BM25

- **`src/memory/`** (absorbed from the former `memoryfold/` crate) — fold-native episodic
  memory retrieval, now a module of the engine crate. Ingest is **ADD-only**: records are
  kept in a store rather than rewritten. The benchmark binaries live in `src/bin/` (87
  files at `0a773cb`, including `memorybench`, `locobench_agent`, `membench`, `evomemory`
  and `webagents_longctx`).
- **`bm25/` = `iotadb-bm25`** — the **one** BM25 scoring formula, with no index of its own.
  Owner rule (2026-11-16): BM25 has one home, iotadb; before this crate the same Okapi BM25
  math existed in more than one place. `lex_bm25` scores with it (`src/lex_bm25.rs:1008`),
  and `memory`'s doctree reads its `K1`/`B` constants (`src/memory/doctree.rs:66-68`).

### How crawled pages land here (and where they do not)

The Webfold API's crawl path posts NDJSON documents to the **posting face**
(`/:table/posting/ingest`, `{id,text,payload}`) and those become BM25 documents in the
per-tenant posting table. The engine *also* offers content-addressed chunk writes
(`put_chunk`) and indexed commits (`commit_indexed`), which is what a chunk-oriented
workload (for example an MLPerf-style "un-cached training chunk read" lane) needs — but
the crawl ingest path does not use them today. Stating that here so the next reader does
not have to rediscover it.

---

## 8 · Other capabilities in the crate

| Area | Where | What |
|---|---|---|
| Ontology | `src/ontology/` | the one implementation; OWL/Turtle, OpenAPI/GraphQL/SQL importers; conflict resolution; reasoning; reflective face; domain catalogues |
| Review pipeline | `src/review.rs`, `docs/REVIEW-RUNBOOK.md`, `docs/REVIEW-SCHEMA.md` | the review/runbook schema and driver |
| AI bill of materials | `src/bom.rs` | BOM types sealed by `DatasetStore::render_bom` (ported from `modelfold::vision::corpus`) |
| Trace ontology | `src/trace_sink.rs` | persists `crate::memory::trace_ontology::TraceNode` into a `Lorelake` via `commit_indexed_onto` |
| ML-ops | `src/experiment.rs` | experiment-run store — the fold-shaped answer to MLflow / ClearML / W&B / Aim / ZenML / ModelDB / ORMB |
| Workflow | `src/workflow.rs` | workflow store |
| Decision layer | `src/jev.rs` | Jev-class decisions (Part 4 of the embed-plane work) |
| Observability bridge | `src/otlp.rs` | OTLP/JSON → iotadb: decode span records from the syndesi JSONL wire format and the OTLP resource-spans envelope |
| IoT | `src/mqtt.rs` | native MQTT v3.1.1 client (the protocol lives here, not in a third-party crate) |
| Object store | `src/s3.rs`, `src/s3_loop.rs` | S3-compatible `GET`/`PUT`/`HEAD`/`DELETE` over Lorelake; manifest-driven immutable-segment loop |
| Search compat | `src/meili.rs` | Meilisearch-compatible surface over the posting face |
| Data landing | `src/prisma.rs` | land a Prisma/Neon/Upstash/Vercel SaaS app without rewriting the migration |
| Partitioning | `src/partition.rs` | content-defined column partitioning + per-partition min/max so a predicate scan can skip whole partitions |
| SQLite | `src/sqlite.rs` | read-only SQLite file reader (full-table scan, WAL-aware, zero dependencies) |
| Shims | `src/masq.rs` | drop-in replacements for the external crates the monolith used to `use` directly |
| Client | `src/client.rs` | the iotadb client — columnar/relational + authz (SpiceDB/Zanzibar-compatible) |

## 9 · Features and build

```toml
[dependencies]
iotadb = { git = "https://github.com/webfold-ai/iotadb" }
```

Crate features (`Cargo.toml`): `default = ["native"]`, `native`, `wasm`. The `native`/`wasm`
flags were inherited from `iotadb-core`; the citation-gate's live clients (Semantic
Scholar, Crossref) are **off by default**, so the default build needs no HTTP stack.

## 10 · Gates, proofs and known status

`docs/NIX.md` records a Nix gate run (2026-10-23, x86_64-linux, Nix 2.34.6, cold
start). Quoted as recorded there — **not re-run here**:

| Gate | Recorded result |
|---|---|
| `test` | **pass**: 476 passed, 2 ignored (lib); 74 passed, 12 ignored (`iotadb-log`) |
| `fmt` | **fail**: 847 diff hunks (the tree is not `cargo fmt` clean) |
| `clippy` | **fail**: 79 errors in the lib, 96 in lib tests |
| `doc` | **fail**: `iotadb-log` has 3 unresolved intra-doc links; cargo stops there, so the `iotadb` crate's own docs were not checked |
| `deny` | **fail**: 3 wildcard dependencies (`hashtrinity`/`transport` git deps without `version`, path dep `iotadb-log`); `iotadb` itself had no `license` field (now `Apache-2.0`) |
| `audit` | **fail** for configuration (`cargo-audit` rejects `.cargo/audit.toml`'s `database.source`); with that file aside the lock carries **5 advisories** (rustls 0.23.45 ×4, rustls-webpki 0.103.15 ×1) |
| default `cargo test` (examples included) | **fail** (2026-10-23): `examples/mrl_bench.rs` then imported `iotadb::mrl`, which PR #15 had replaced with `iotadb::matryoshka`. Both names have moved since: `matryoshka` was deleted in Orca item 183 slice 1 and `src/mrl.rs` exists again, so this reason is dated; whether the example compiles at `0a773cb` was not re-measured (needs a build) |

No gate was weakened to obtain those results and no product code was edited; the
findings are the repository's. Because a gate table is only as fresh as its run, treat
the above as **dated** and re-run the gates before relying on it.

Proof lineage: each face is a proven Lean primitive in the Song corpus
(`Table`/`Web`/`Tabular`, `proof/Runtime/Iotadb`); `iotadb-log` is std-only and
Aeneas-extractable; `src/review.rs` and `docs/REVIEW-*.md` describe the review schema
the repository's own process runs against.

Measured artifacts in-tree: `bench-results/lanes_bench.json`,
`bench-results/mrl_bench_renorm.json`, `bench-results/mrl_bench_norenorm.json`.
External, comparable point-get figures come from the udb-bench campaign (sangstore
1335 ns vs RocksDB 8744 ns for point reads at 1M keys) — that number is **not**
produced by this repository, and any "501 ns" style claim must be pinned to a named
run and build before it is used as a baseline.

## 11 · Tests that pin the guarantees

`tests/` covers store durability (`snapshot_durability.rs`, `store_zero_tail.rs`),
cross-process behaviour (`store_cross_proc.rs`, `legacy_persisted.rs`), big records
(`store_big_records.rs`), properties (`store_properties.rs`), snapshots
(`snapshot_bench.rs`), the trace sink (`trace_sink_bench.rs`, `trace_sink_restart.rs`),
the review pipeline (`review_pipeline.rs`) and the ontology CLI
(`ontology_reflect_cli.rs`), plus the gate checks that no writer appends unframed bytes
(`no_unframed_append_writers.rs`) and that the tree does not depend on the retired
bedrock crate (`no_bedrock.rs`).

## 12 · Limits (stated, not hidden)

- The vector, column/fold, stream, S3, Meilisearch, rel-graph and SQL faces are
  **RAM-only** in the current daemon build; only the row (RESP) and posting faces are
  durable there. The underlying code for the others exists and is tested in-process.
- `kleis`'s `provider/` sub-workspace is not imported.
- The `fmt`, `clippy`, `doc`, `deny` and `audit` gates were failing as recorded above.
- The default `cargo test` fails because of one stale example import.
- The engine header's "hashtrinity `Table`" wording predates the move to `wirefold`.
- The README documents the code, not the wish list: where a capability is RAM-only,
  stubbed, or only reachable through another crate, that is said here.

## 13 · Where the rest of the stack lives

| what | where |
|---|---|
| **the store** | this repository — `webfold-ai/iotadb` |
| **the evals** | `webfold-ai/agent-evals` (one binary, closed-form scoring) |
| **the gates** | `webfold-ai/caretaker` (policy, provenance, scope) |
| **the training** | `webfold-ai/webtrainer` (distributed fleet, Gram/RidgeFold shards) |
| **the models** | `webfold-ai/modelfold`, `webfold-ai/seed-format` |
| **the serving** | `webfold-ai/peregrine-ng`, `webfold-ai/ai-gateway`, `webfold-ai/guardfold` |
| **the statistics** | `webfold-ai/statfold` |
| **the product** | `webfold-ai/webfold` |
| **the agent** | `webfold-ai/webfold-coding-agent` |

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

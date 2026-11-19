# iotadb-server

A standalone, Dockerized IotaDB daemon. Ported from the monolith's own `src/bin/iotadb_server.rs`
onto the `iotadb` engine crate in this workspace (formerly the separate [`iotadb-core`](https://github.com/webfold-ai/iotadb-core) repo), which carries the
[`servelet`](https://github.com/webfold-ai/servelet) HTTP stack and the
[`transport`](https://github.com/webfold-ai/transport) crate, instead of depending on the whole
monolith.

## What's real

Three network faces, all backed by genuinely-implemented code in `iotadb`:

| Port | Protocol | Face | Backing code |
|---|---|---|---|
| `:8080` | HTTP | column/fold, vector faces (RAM) and the posting face (durable) | `iotadb::http` |
| `:8080` | HTTP | `/rel/write`, `/rel/delete`, `/rel/check` — authzed-shaped rel-graph | `iotadb::RelGraph::{relate,unrelate,check}` |
| `:6379` | RESP2 | row face — real `redis-cli`/`ioredis` compatible | `iotadb::resp::serve` |
| `:5432` | Postgres wire | SQL face | `iotadb::resp::pg_serve` |

### The rel-graph face

`iotadb::RelGraph` is a real, tested authzed/Zanzibar-shaped relationship-tuple engine —
`relate`/`unrelate` write and delete edges, `check` is a faithful FIFO-worklist port of
`Iotadb.lean:351-357`'s transitive userset-rewrite walk (see `iotadb`'s own doc comments).
It existed in iotadb as a Rust API but was **not previously wired to any wire protocol** — this
binary is the first thing to expose it over HTTP:

```
POST /rel/write  {"ns":"docs","object":"doc1","relation":"viewer","subject":"user:alice"}
POST /rel/check  {"ns":"docs","object":"doc1","relation":"viewer","subject":"user:alice"}
  -> {"allowed":true}
POST /rel/delete {"ns":"docs","object":"doc1","relation":"viewer","subject":"user:alice"}
```

### The Postgres-wire face

`iotadb::resp::pg_serve` is a genuine, socket-tested implementation (StartupMessage
handling, simple query protocol) — confirmed via `iotadb`'s own `resp::tests::spawn_pg_server`
and `resp::tests` module. A real `psql` client can connect. **Scope, stated honestly** (per
`iotadb`'s own doc comments): `SELECT <agg>(<col>|*) FROM <table> [WHERE ...] [GROUP BY ...]
[LIMIT n]` plus DDL/DML (`CREATE`/`INSERT`/`UPDATE`/`DELETE`) — not ORDER BY, not joins, not
multi-row `INSERT ... VALUES (...), (...)`.

## What's NOT real (disclosed gaps, not fabricated)

- **No dedicated-space-vs-shared-datalake deployment mode switch.** Checked
  `iotadb`'s `partition.rs`, `mod.rs`, and `client.rs` for this concept before writing
  anything. It does not exist. The closest real things are `IotadbMode::{Embedded,Remote,None}`
  (a *client* connection topology, not a server tenancy mode) and a per-table
  `space: Option<&'static str>` ontology annotation (a schema field, not a deployment mode). This
  binary runs one process serving one address space; there is no per-tenant isolation switch to
  turn on.
- **No dedicated authzed-compatible gRPC API.** `/rel/*` is a plain HTTP/JSON face over the real
  `RelGraph` primitive, not the SpiceDB/authzed gRPC wire protocol itself.

## Running

```
docker build -f iotadb-server/Dockerfile -t iotadb-server .   # from the repository root
docker run -v iotadb-data:/data -p 8080:8080 -p 6379:6379 -p 5432:5432 iotadb-server

curl http://localhost:8080/
redis-cli -p 6379 SET foo bar
psql -h localhost -p 5432 -U anyone -d anything
```

## Building from source

```
cargo build --release
```

Depends on the `iotadb` engine crate by path (workspace member; see `Cargo.toml`); its HTTP types are re-exported as
`iotadb::http_stack`. Never depends on the monolith itself.

## Durability

The whole **row face (RESP2)** is durable: every write to a string, list, sorted set or hash key (`SET`, `GETDEL`,
`INCR*`, `RPUSH`/`LPUSH`, `BLPOP`/`BRPOP`, `LREM`, `LTRIM`, `ZADD`, `ZREM`, `ZREMRANGEBYSCORE`, `HSET`, `HDEL`, `HINCRBY`,
`DEL`, `EXPIRE`/`PEXPIRE`, `FLUSHALL`) is journaled to `$IOTADB_DATA_DIR/rows.log` (fsynced before the reply) and replayed on start; TTLs are kept as
absolute deadlines, so a key that expired while the server was down stays gone. Checked with `kill -9` and a
restart (strings), and by restart tests with a RAM-only control for every face. The record is the key's whole state, so
a write to a very large list, sorted set or hash rewrites all of it.

The **posting face (HTTP)** is durable too, in `$IOTADB_DATA_DIR/posting.log` (same `iotadb-log` framing: fsync before the
reply, torn tail dropped, damaged record = startup error, compaction at open). A record is a whole-document operation
(`PUT_DOCS`, `DEL_DOCS`, `DROP`), so a write costs O(documents written), and one HTTP request is one record: all or
nothing. The BM25 segment is rebuilt by the first search after a write and cached until the next, so a search after a
write costs O(that table's corpus). Wire surface (NDJSON; `<t>` is the table):

| Request | Body / query | Response |
|---|---|---|
| `POST /<t>/posting/ingest` | lines `{"id":N,"text":"..","payload":".."}` (`payload` optional string), upsert by id | `{"table":..,"docs":total,"upserted":n}` |
| `POST /<t>/posting/delete` | lines `{"id":N}`; unknown ids ignored | `{"table":..,"deleted":n,"docs":total}` (404 for an unknown table) |
| `DELETE /<t>/posting` | | `{"table":..,"dropped":true}` |
| `GET /<t>/bm25?q=..&k=10&mode=or` (or `and`) | `k` 1..1000, `mode=and` needs every term | one line per hit, best first: `{"id":N,"score":S,"payload":".."}` |
| `GET /<t>/search?q=tok`, `/<t>/search_prefix?q=pre` | | `{"id":N}` lines (membership, no score) |

Limits: 1 MiB per text and per payload, 10 000 documents per request; ids are non-negative integers. A line that is not
valid, or a journal write that fails, rejects the whole request (400 / 500) and applies none of it.

**Not durable yet:** the column/fold, vector, stream, S3 (`/s3`) and Meilisearch (`/meili`) faces behind the HTTP port, the
rel-graph and the SQL face; they are RAM-only and are lost on restart. Without `IOTADB_DATA_DIR` the server exits;
`IOTADB_EPHEMERAL=1` opts in to a RAM-only run (and seeds the demo corpus).

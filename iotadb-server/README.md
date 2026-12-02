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

The **relation face (`/rel/*`)** is durable: each `(namespace, object#relation)` set is a content-addressed chunk in
`$IOTADB_DATA_DIR/rel` (a `Lorelake`), sealed to disk before the reply; a write that cannot be made durable is a 500 and is
not visible afterwards. Its write cost grows with the number of sets (measured: 7 ms at 100 sets, 73 ms at 20 000).

The **event log face** is durable too (`$IOTADB_DATA_DIR/events/<table>.log`, `src/event_log.rs`).

**Not durable yet:** the column/fold, vector, stream (queue) and Meilisearch (`/meili`) faces behind the HTTP port and
the SQL face; they are RAM-only and are lost on restart. `/s3` is durable when `IOTADB_LAKE_DIR` is set: PUT, multipart complete, bucket create and DELETE are sealed (fsynced) before the reply, and a deleted object stays deleted (`iotadb-server/tests/s3_restart.rs`, SIGKILL, RAM-only control and mutants; green on the build box 2026-11-30). Without a lake directory `/s3` is RAM-only. Without `IOTADB_DATA_DIR` the server exits;
`IOTADB_EPHEMERAL=1` opts in to a RAM-only run (and seeds the demo corpus).

## Authentication and binding

Every face needs a kleis API key, and the listeners bind `127.0.0.1`; see `SECURITY.md` for the rules and the two
explicit opt-ins (`IOTADB_ALLOW_NON_LOOPBACK_BIND`, `IOTADB_ALLOW_UNAUTHENTICATED`). `IOTADB_KLEIS_DIR` and
`IOTADB_AUTH_TENANT` are required; a key needs the scope `iotadb:access`. HTTP: `Authorization: Bearer <key>`; RESP2:
`AUTH <key>` first; Postgres wire: the key is the password.

## Planner API (`/plan/v1/*`)

The ontology planner over HTTP: store action specs and incident goals, plan an incident, have a named human approve the
gated steps, then run the plan. It is **off unless configured**, and half a configuration is a startup error rather than
an open endpoint.

| variable | meaning |
|---|---|
| `IOTADB_KLEIS_DIR` | the kleis credential store that holds the API keys (single writer: one server per directory); required by every face, not only this API |
| `IOTADB_PLAN_TENANT` | the one kleis tenant this deployment serves; keys from any other tenant get 401. Must equal `IOTADB_AUTH_TENANT` when both are set |
| `IOTADB_PLAN_EXECUTORS` | path to a JSON table `{"<action_type_id>": {"url": "https://...", "token_env": "VAR"}}` |
| `IOTADB_PLAN_STEP_TIMEOUT_SECS` | how long a step may take before it is recorded as failed (default 60) |
| `IOTADB_DATA_DIR` | required; the store is sealed to `$IOTADB_DATA_DIR/ontology` after every change |

Send `Authorization: Bearer <kleis key>`. Scopes: `plan:read` (GETs), `plan:write` (specs, goals, planning),
`plan:approve` (approvals), `plan:run` (runs and abandoning one). A missing, unknown, revoked, expired or other-tenant
key is a bare 401; a valid key without the scope is 403. Every plan request also needs `iotadb:access` (the faces' guard). The requester, approver and runner recorded in the store come
from the key (`<tenant>:<owner>`), never from the request body, and **a principal cannot approve a plan it requested**.

```
POST /plan/v1/specs               an ActionSpec (preconditions, adds, retracts, approval)
POST /plan/v1/goals               {"incident_kind", "goal": [facts]}
POST /plan/v1/plans               {"incident_kind", "strict": true}  -> the recorded plan, with its plan_id
POST /plan/v1/plans/:id/approve   {"action_type_id"}                 -> the grant
POST /plan/v1/plans/:id/run       -> 202 {run_id}; carried out in the background
GET  /plan/v1/runs/:id            the run and its step rows (poll this)
POST /plan/v1/runs/:id/abandon    {"reason"}  for a run stuck after a crash
```

How a run behaves (all of it tested in `src/ontology/plan_exec.rs` and `iotadb-server/src/plan_api.rs`):

- A run starts only if re-planning gives the **same plan id**, so a changed fact, spec or goal makes an approved plan
  stale (409). A spent plan cannot be run twice.
- Before each step its preconditions are re-checked against the current store and a gated action must still have its grant.
- Intent is written before the action and the result after. A step is performed by POSTing the step to the URL configured
  for its action, with an `Idempotency-Key` (`<run_id>#<step>`) and, if configured, a bearer token. Any 2xx is success;
  anything else, a transport error or a timeout is failure. Redirects are not followed.
- A failed step writes **no effects**, ends the run, and is not retried or rolled back. A timeout is recorded as "outcome
  unknown", because the action may have run.
- On success the spec's `retracts` then `adds` are written into the store. An effect that cannot be placed (for example an
  `add` that replaces a property value without retracting the old one) fails the run and says the action did run.
- If the process dies mid-step the run stays in flight and nothing continues it; `abandon` it and look at the step row.

Not provided: rate limiting, a list-all-plans route, and executors for any particular system. The executor table is the
seam: each target is a service that performs the action and answers 2xx.

### Shared task claims over HTTP and MCP

The configured planner serves one task graph for its Kleis tenant. Use the same bearer credential on either interface. Reads need `plan:read`, mutations need `plan:write`, and both need `iotadb:access`. Telos records the verified key owner's subject as the claimant. For a key without an owner subject it records the key ID instead.

| Action | HTTP POST path | MCP tool | JSON arguments |
| --- | --- | --- | --- |
| Create a root | `/plan/v1/tasks/create` | `plan_task_create` | `{"task":{"id":"gate","title":"Verify release"}}` |
| Add children | `/plan/v1/tasks/decompose` | `plan_task_decompose` | `{"parent":"gate","children":[{"id":"check","title":"Check build"}]}` |
| Read state and blockers | `/plan/v1/tasks/status` | `plan_task_status` | `{"id":"check"}` |
| Claim | `/plan/v1/tasks/claim` | `plan_task_claim` | `{"id":"check"}` |
| Complete | `/plan/v1/tasks/complete` | `plan_task_complete` | `{"id":"check"}` |

Each task spec accepts an optional `depends_on` array of task IDs. A claim requires completed dependencies on the task and all its ancestors. Competing claims have one winner. A retry by the same principal returns its existing claim. Only that principal can complete the task.

MCP clients POST JSON-RPC to `/plan/v1/mcp`. The server supports initialization, tool discovery and calls. For example, use `{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"plan_task_status","arguments":{"id":"check"}}}`. HTTP returns a `tasks` array. MCP returns it in `result.structuredContent`. A blocked claim returns HTTP 409 or an MCP tool error with `structuredContent.status` equal to 409.

Both interfaces open the same tenant-scoped Telos journal under `$IOTADB_DATA_DIR/ontology/task-graphs`. Telos validates, assigns and syncs each accepted change before the server replies. Task completion records the claimant's decision. The existing plan-run endpoint handles executor actions and approvals separately.

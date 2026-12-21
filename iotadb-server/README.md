# iotadb-server

A standalone, Dockerized IotaDB daemon. Ported from the monolith's own `src/bin/iotadb_server.rs`
onto the `iotadb` engine crate in this workspace (which absorbed the former `iotadb-core` repository), which carries the
[`servelet`](https://github.com/webfold-ai/servelet) HTTP stack and the
[`transport`](https://github.com/webfold-ai/transport) crate, instead of depending on the whole
monolith.

## Operational endpoints and upgrade drain

`GET /metrics`, `/version` and `/readyz` are mounted on every node role **inside the
same Kleis authentication gate as every other HTTP route**. Supply the existing
Bearer credential; there is no public health/metrics exception. `/metrics` uses
Prometheus text format 0.0.4. Search counters/histograms and refusal counts are
process-local; lake gauges describe the loaded snapshot, refreshed on startup
and successful manual/watcher reload. Manifest lines count the on-disk index;
chunks count the loaded resident/backed objects. RSS is best-effort on Linux.

`/version` reports `git_sha`, `build_timestamp` (Unix epoch seconds), `node_role`
and `draining`. Builds outside a Git checkout must set `IOTADB_BUILD_GIT_SHA`;
`SOURCE_DATE_EPOCH` provides a reproducible timestamp. Unknown provenance is
reported as `unknown`, never inferred from an unrelated installed binary.

Startup loads the configured lake before accepting HTTP. `/readyz` is 200 after
that load and 503 during drain. On SIGTERM or SIGINT, readiness changes immediately,
new connections stop, and existing non-operational requests are refused with 503
(after authentication). Existing HTTP work, including response writes and TLS,
has up to `IOTADB_DRAIN_SECS` (default 15) to finish; idle keep-alives and stalled
handshakes may consume that deadline. The process then exits 0, cancelling work
still outstanding at the deadline. RESP/PG accept loops stop on the signal too;
the bounded in-flight drain applies to HTTP, not RESP/PG sessions. Scrape version,
readiness and draining on an existing keep-alive while the listener is stopped.
These hooks do not perform a cluster rollout or guarantee zero-downtime routing.

## What's real

Three network faces, all backed by genuinely-implemented code in `iotadb`:

| Port | Protocol | Face | Backing code |
|---|---|---|---|
| `:8080` | HTTP | column/fold, vector faces (RAM) and the posting face (durable) | `iotadb::http` |
| `:8080` | HTTP | `/rel/write`, `/rel/delete`, `/rel/check` — authzed-shaped rel-graph | `iotadb::rel_store::DurableRel::{relate,unrelate,check}` |
| `:6379` | RESP2 | row face — real `redis-cli`/`ioredis` compatible | `iotadb::resp::serve` |
| `:5432` | Postgres wire | SQL face | `iotadb::resp::pg_serve` |

### The rel-graph face

`iotadb::rel_store::DurableRel` (the one relation store; the in-memory `RelGraph` was deleted in Orca item 183) is a real, tested authzed/Zanzibar-shaped relationship-tuple engine —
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
  `DurableRel` primitive, not the SpiceDB/authzed gRPC wire protocol itself.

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

## Review memory and Oxynote links

On a Kleis-authenticated server, `POST /review/v1` stores GitHub review comment
metadata in the existing iotaDB posting journal. Reserve the posting table prefix
`__iotadb_review_v1_` for this API. Raw posting routes refuse that prefix. Check
for existing tables with that prefix before upgrading. Keep the journal private
and do not expose it through an older binary without the route guard.

Every request needs `iotadb:access`. The server takes the tenant from the verified
key. Only a key bound to an active Kleis account can use `user:<owner_sub>`
permissions. A machine key with the same owner or subject gets no user grants.
In that tenant, Kleis must grant the principal `read` on `workspace:<workspace>`,
`oxynote:<workspace>:<page>` and `repo:github.com/<owner>/<name>`. The public
relationship routes cannot grant these Kleis permissions. Use the trusted
identity provisioner for the grants.

For unattended import, issue an unbound key with the additional scope
`iotadb:review:import`. Grant `importer:<key_id>` the three reads above and
repository `record` only for its inputs. This key can only submit `record`,
even if granted other relations. A replacement key needs its own grants.
An account-bound key carrying the importer scope is refused. Keep ordinary
viewer accounts free of `record`, `link` and `retract` grants.

Send a JSON object such as
`{"workspace":"w","page":"p","action":{"op":"recall","repo":"github.com/example/app"}}`.
The request limit is 8192 bytes. Workspace, page and block IDs use ASCII letters,
digits, dots, underscores and hyphens, up to 128 bytes. The actions are as follows.

| Operation | Input in action | Effect and additional grants |
| --- | --- | --- |
| `record` | `review` from the miner | Requires repository `record`. Returns an opaque evidence ID and durability flag. |
| `link` | `block`, `id` | Requires page `edit` and repository `link`. Returns a relative `href` and positive integer `generation`. |
| `resolve` | `block` | Reads the current evidence and `generation` for this page block. |
| `unlink` | `block`, `id`, `generation` | Requires page `edit` and repository `link`. Removes just this binding. |
| `recall`, `expertise` | `repo`, optional `file` and numeric `pr` | Reads distinct live evidence linked on this page. Expertise cites each record and orders reviewers by distinct PRs, distinct files, latest review time, then login. |
| `retract` | `block`, `id`, `generation`, `operation_id`, `reason` | Requires page `edit` and repository `retract`. Permanently withdraws this evidence everywhere in the tenant and returns a receipt. |
| `retract_status` | `operation_id` | Returns the same receipt to the original account with the original workspace, page and current retraction permissions. |

Run `scripts/review-memory.py w p record COMMENT_ID` from the reviewed
checkout. The script uses the GitHub CLI to project comment metadata and emits
the JSON request for an authenticated client. A trusted importer must verify
origin and source. The server checks the tuple, UTC timestamp, revision and
source URL for consistency but cannot attest GitHub authorship offline. Treat
`record` as an importer privilege. The tenant, canonical repository and comment
ID identify one immutable observation. A changed tuple for the same ID or a
re-import after retraction returns 409. No comment body enters the journal.

Link the returned ID to a block before recall. Run the script with `w p recall`
or `w p expertise --file src/lib.rs` from another checkout of the same origin.
A page holds at most 1000 distinct block IDs including retired ones. A retry
of an active link to the same evidence returns its current generation. Linking
different evidence to an occupied block returns 409. After unlink, a new link
increments the generation even if it points to the same evidence. Existing
bindings start at generation 1. Never serve an upgraded journal with a
pre-unlink reader, which would ignore the retired flag.

The returned `GET /oxynote/v1/<workspace>/<page>/<block>` resolves to JSON or
an HTML preview with a source link for `Accept: text/html`. Missing, withdrawn
and disallowed links give an authenticated viewer the same 404. Responses
disable caching. Keep only the opaque reference on the page.

Nexus must map each signed-in session to its own account-bound identity and
recheck workspace, document and repository access on every request, including
previews and rankings. Fail closed on stale authorization. A shared probe key
cannot represent a viewer. Keep keys out of URLs and browsers. The transitional
Oxynote links should resolve through Nexus and keep iotaDB as the only source of
evidence. Removing a document link must never trigger global retraction.
This API does not install the session adapter or update the editor.

### Verified Nexus viewers and live read grants

The Kleis store operator controls the service launcher and already provisions
accounts and their account-bound keys. Before binding, this operator must check
the immutable user ID in the authenticated Nexus identity authority for the
configured tenant and independently verify the corresponding active Kleis
account. The server trusts that operator's explicit attestation. It cannot
verify an external directory by itself. Never derive this association from
email, matching names, a workspace, key labels or browser input.

On Linux, the operator can give iotaDB one end of an unnamed Unix stream
socketpair as standard input. The kernel-reported peer UID must own the Kleis
directory. Keep the parent end private to that supervisor. Never forward the
channel to a client or expose it over a listener. The server uses its existing
Kleis writer. No separate process opens the store during service.

Here is a synthetic Python launcher for a pre-provisioned test directory with
an active `editor` account, its own viewer key and the usual workspace, page
and repository grants. Use the built binary and unique ports for each fixture.
The supervisor holds no viewer key.

```python
import json, socket, subprocess

def start(binary, auth_dir, data_dir, ports):
    parent, child = socket.socketpair()
    parent.settimeout(10)
    with child:
        server = subprocess.Popen([binary, *map(str, ports)], stdin=child, env={
            "IOTADB_AUTH_TENANT": "alpha", "IOTADB_KLEIS_DIR": str(auth_dir),
            "IOTADB_DATA_DIR": str(data_dir), "IOTADB_REVIEW_CONTROL": "socketpair",
        })
    return server, parent.makefile("rwb", buffering=0)

def change(channel, op, **fields):
    line = dict(tenant="alpha", account="editor", op=op, **fields)
    channel.write(json.dumps(line).encode() + b"\n")
    reply = json.loads(channel.readline())
    if reply != {"ok": True}:
        raise RuntimeError(reply)

# server, channel = start(binary, auth_dir, data_dir, (8081, 6380, 5433))
# change(channel, "bind", nexus_user_id="nx-104")
# After the first successful viewer call, exercise each change separately.
# change(channel, "revoke_repo_read", repo="github.com/example/app")
# change(channel, "grant_repo_read", repo="github.com/example/app")
# change(channel, "revoke_page_read", workspace="w", page="p")
# change(channel, "grant_page_read", workspace="w", page="p")
```

The protocol accepts one JSON object per line, at most 4096 bytes including
the newline. Wait for the reply before sending another command. A successful
reply is `{"ok":true}`. The bind operation stores one direct Kleis tuple
`user:editor#review_nexus @ nexus:nx-104` in the configured tenant. Retrying
the same pair is safe. Reassigning either side is refused. The tuple follows
the account's deletion lifecycle. Tenant, account, immutable ID, workspace
and page must each use 1–128 ASCII letters, digits, dots, underscores or
hyphens, excluding `.` and `..`. Repository coordinates use the review
API's canonical format. Bind grants no permissions. Only the named bound
account's direct `read` on one page or repository can change.

Errors return `{"ok":false,"error":"invalid"}`, or the code `conflict`,
`unbound`, `storage` or `still_granted`. The last code means Kleis removed
the direct grant and an inherited read still applies. Resolve that separate
grant with the identity operator. A lost reply is inconclusive. Reissue the
same desired state and check the next request. Successful changes are synced
before acknowledgment. Each new request rechecks the applicable permissions,
including exact retries and status lookups. A response already in flight
cannot be recalled.

* With the variable unset, there is no control channel. Previously standalone
  tenants keep the ordinary account-bound review API. They have no mapped
  viewers. Enabling control durably requires explicit bindings for all human
  review access in that tenant, including on later unsupervised starts.
  Provision before directing users to the service. Older binaries do not
  enforce this requirement. Keep them away from enrolled stores.
* Invalid configuration, missing authentication, an unsuitable socket or a
  different owner prevents startup. Invalid complete commands are rejected.
  Disconnect, truncated or oversized input ends control for this process.
  Existing bindings, permissions and the binding requirement persist. Restart
  with a fresh pair to administer it again.
* Import remains a separate record-only role. No setup issues a key or
  exchanges a Nexus session. The operator still provisions each viewer's
  own key through the trusted account issuer.

For each signed-in viewer, including recovery, the Nexus backend calls
`GET /review/v1/viewer` with the same per-viewer bearer it will use on the
review operation. A successful private, non-cacheable response looks like
`{"tenant":"alpha","nexus_user_id":"nx-104","actor":"user:editor"}`.
Compare tenant and authenticated immutable ID exactly and match the returned
actor on receipts. A 401 or 403 from the face, neutral 404 for an unavailable
binding, mismatched response or transport error must stop the operation.
Identity alone never authorizes a read or proves a retraction succeeded.

The following fixture client uses the same in-memory credential and loopback
server for both calls. In a paired run pass the authenticated session's ID,
the tenant from trusted configuration and the key selected for that session.
After a read revocation the identity still resolves and the recall returns
404. Never log credentials or cache review responses.

```python
from http.client import HTTPConnection

def recall(port, tenant, session_id, key):
    def call(method, path, body=None):
        conn = HTTPConnection("127.0.0.1", port, timeout=10)
        try:
            conn.request(method, path, body, {"Authorization": "Bearer " + key,
                                               "Content-Type": "application/json"})
            response = conn.getresponse()
            if response.status != 200:
                raise PermissionError(response.status)
            return json.loads(response.read())
        finally:
            conn.close()
    viewer = call("GET", "/review/v1/viewer")
    if (viewer["tenant"], viewer["nexus_user_id"]) != (tenant, session_id):
        raise PermissionError("identity mismatch")
    return call("POST", "/review/v1", json.dumps({"workspace":"w", "page":"p",
        "action":{"op":"recall", "repo":"github.com/example/app"}}))
```

### Removing a link and recovering a retraction

Use the current generation from `link` or `resolve`. Compare it and the evidence
ID with the saved document relation before confirmation. These example actions
use `E` for the returned 64-character evidence ID.

```json
{"workspace":"w","page":"p","action":{"op":"unlink","block":"b","id":"E","generation":1}}
```

The response is `{"unlinked":true,"generation":1}`. An exact repeat succeeds
until the block is reused. Reads of the removed link fail immediately. Page
recall and rankings retain an observation only if another live block on that
page still cites it. Other pages keep their links.

For a tenant-wide retraction, persist a unique operation ID and the full
request before sending. Use 1–128 ASCII letters, digits, dots, underscores or
hyphens for the ID. The reason must be `incorrect`, `superseded` or `sensitive`.
Requests missing the operation ID, reason or generation are refused.

```json
{"workspace":"w","page":"p","action":{"op":"retract","block":"b","id":"E","generation":1,"operation_id":"op-123","reason":"incorrect"}}
```

The first successful call writes the tombstone and receipt together in one
durable posting journal record. All links, recall results and expertise
citations for this evidence disappear on the next read. RAM-only mode cannot
issue a durable receipt. The server derives the actor, tenant, repository,
scope and UTC time. A successful response looks like this.

```json
{"retracted":true,"operation_id":"op-123","actor":"user:alice","tenant":"alpha","workspace":"w","page":"p","block":"b","generation":1,"id":"E","repo":"github.com/example/app","reason":"incorrect","scope":"tenant","at":"2026-12-21T00:00:00Z"}
```

After a lost reply, retry the exact request or ask for status directly,
without first resolving the withdrawn evidence.

```json
{"workspace":"w","page":"p","action":{"op":"retract_status","operation_id":"op-123"}}
```

Both paths recheck the initiating account's current rights on the original
workspace, page and repository and return the original receipt even after
restart or block reuse. Confirm only a matching 200 receipt. Keep uncertain
outcomes pending. Malformed requests return 400, authentication failures
401 or 403, and changed arguments for an authorized operation 409.
Denial, an unknown operation, a stale binding and withdrawal by a different
operation can all return the same 404. None proves success.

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
